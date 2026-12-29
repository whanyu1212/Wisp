"""Strict, bounded discovery of Agent Skills metadata."""

from __future__ import annotations

import errno
import os
import re
import stat
from collections.abc import Callable, Mapping
from dataclasses import dataclass, replace
from pathlib import Path, PurePosixPath
from typing import Any, TypeVar

from wisp.plugins.manifests import validate_relative_subpath
from wisp.plugins.models import (
    CACHE_DIR_NAME,
    INSTALLED_FILENAME,
    InstalledPluginRecord,
    PluginDiagnostic,
    PluginError,
    ProjectPluginDeclarations,
)
from wisp.plugins.project import load_project_plugin_declarations, resolve_project_local_plugins
from wisp.plugins.store import PluginStore
from wisp.skills import filesystem as skill_filesystem
from wisp.skills.metadata import (
    SkillMetadataError,
    read_plugin_command_metadata,
    read_skill_metadata,
)
from wisp.skills.models import (
    MAX_SKILL_SEGMENT_LENGTH,
    SKILL_SEGMENT_PATTERN,
    PluginCommandEntry,
    SkillCatalog,
    SkillDiagnostic,
    SkillDiagnosticCode,
    SkillDiagnosticSeverity,
    SkillDirectoryLink,
    SkillEntry,
    SkillSource,
)
from wisp.skills.prerequisites import check_prerequisites
from wisp.tools.context import ToolContext
from wisp.tools.files.paths import is_protected_path, matches_protected_pattern

MAX_FRONTMATTER_BYTES = 16 * 1024
_MAX_DUPLICATE_BYTES = 64 * 1024
_USER_SOURCES = frozenset({"user:wisp", "user:agents"})
MAX_ROOT_ENTRIES = 256
MAX_ROOT_FRONTMATTER_BYTES = 256 * 1024
MAX_CATALOG_SKILLS = 256
MAX_CATALOG_COMMANDS = 256
_SKILL_SEGMENT_RE = re.compile(rf"^{SKILL_SEGMENT_PATTERN}$")
_EntryT = TypeVar("_EntryT")

# Keep local aliases so discovery's platform-fallback tests can replace one primitive
# without affecting progressive resource loading, which shares the implementations.
_close_windows_handle = skill_filesystem.close_windows_handle
_is_link_like = skill_filesystem.is_link_like
_shared_open_path_file = skill_filesystem.open_path_file
_open_relative = skill_filesystem.open_relative
_open_windows_directory_guard = skill_filesystem.open_windows_directory_guard
_open_windows_metadata_handle = skill_filesystem.open_windows_file_handle
_resolved_open_file = skill_filesystem.resolved_open_file
_resolved_windows_handle = skill_filesystem.resolved_windows_handle
_windows_handle_is_reparse_point = skill_filesystem.windows_handle_is_reparse_point
_windows_handle_to_fd = skill_filesystem.windows_handle_to_fd

_DIRECTORY_FLAGS = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
_FILE_FLAGS = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
_OPEN_SUPPORTS_DIR_FD = os.open in os.supports_dir_fd
_SCANDIR_SUPPORTS_FD = os.scandir in os.supports_fd
_USE_DESCRIPTOR_TRAVERSAL = (
    os.name != "nt"
    and hasattr(os, "O_DIRECTORY")
    and hasattr(os, "O_NOFOLLOW")
    and _OPEN_SUPPORTS_DIR_FD
    and _SCANDIR_SUPPORTS_FD
)
_PATH_FALLBACK_SUPPORTED = os.name == "nt"


@dataclass(frozen=True, slots=True)
class _SkillRoot:
    source: SkillSource
    base: Path
    components: tuple[str, ...]

    @property
    def path(self) -> Path:
        return self.base.joinpath(*self.components)


@dataclass(frozen=True, slots=True)
class _RootScan:
    entries: tuple[SkillEntry, ...] = ()
    diagnostics: tuple[SkillDiagnostic, ...] = ()
    directory_links: tuple[tuple[Path, Path], ...] = ()


@dataclass(frozen=True, slots=True)
class _OpenedRoot:
    fd: int | None
    guards: tuple[int, ...] = ()


class _RootLimitError(ValueError):
    pass


def discover_skills(
    *,
    home_dir: Path,
    project_root: Path | None,
    protected_paths: tuple[str, ...],
    package_root: Path | None = None,
    plugins_root: Path | None = None,
) -> SkillCatalog:
    """Discover one immutable skill catalog from allowed user, plugin, and project roots.

    Precedence order is ``project > user > user:plugin > package:wisp``.
    ``project_root=None`` is the trust boundary: project skill paths are not even
    constructed, much less inspected, until the caller has resolved project trust.
    """

    project_roots: list[_SkillRoot] = []
    user_roots: list[_SkillRoot] = []
    package_roots: list[_SkillRoot] = []
    diagnostics: list[SkillDiagnostic] = []
    project: Path | None = None
    project_specs: tuple[tuple[SkillSource, tuple[str, str]], ...] = (
        ("project:wisp", (".wisp", "skills")),
        ("project:agents", (".agents", "skills")),
    )
    if project_root is not None:
        project, project_diagnostics = _resolve_source_base(project_root, project_specs)
        diagnostics.extend(project_diagnostics)

    home_specs: tuple[tuple[SkillSource, tuple[str, str]], ...] = (
        ("user:wisp", (".wisp", "skills")),
        ("user:agents", (".agents", "skills")),
    )
    home, home_diagnostics = _resolve_source_base(home_dir, home_specs)
    diagnostics.extend(home_diagnostics)
    if project is not None and project != home:
        project_roots.extend(
            _SkillRoot(source, project, components) for source, components in project_specs
        )
    if home is not None:
        user_roots.extend(_SkillRoot(source, home, components) for source, components in home_specs)
    if package_root is not None:
        package, package_diagnostics = _resolve_source_base(
            package_root,
            (("package:wisp", ()),),
        )
        diagnostics.extend(package_diagnostics)
        if package is not None:
            package_roots.append(_SkillRoot("package:wisp", package, ()))

    context = ToolContext(
        cwd=project or home or home_dir,
        protected_paths=protected_paths,
    )
    selected: dict[str, SkillEntry] = {}
    catalog_roots = tuple(root.path for root in (*project_roots, *user_roots, *package_roots))
    directory_links: dict[Path, Path] = {}
    catalog_limit_reported = False

    def _consume_root(
        root: _SkillRoot, *, shadowed_plugin_names: frozenset[str] = frozenset()
    ) -> None:
        nonlocal catalog_limit_reported
        scan = _scan_root(root, context=context, catalog_roots=catalog_roots)
        directory_links.update(scan.directory_links)
        diagnostics.extend(scan.diagnostics)
        for entry in scan.entries:
            if entry.source in _USER_SOURCES:
                entry = replace(entry, override_home=home)
            catalog_limit_reported = _record_selected_entry(
                entry,
                source=root.source,
                root_path=root.path,
                selected=selected,
                aliases=aliases if shadowed_plugin_names else {},
                shadowed_plugin_names=shadowed_plugin_names,
                diagnostics=diagnostics,
                catalog_limit_reported=catalog_limit_reported,
            )

    if plugins_root is None:
        plugin_store_spec = (
            _SkillRoot("user:plugin", home, (".wisp", "plugins")) if home is not None else None
        )
    else:
        expanded_plugins_root = plugins_root.expanduser()
        if _is_link_like(expanded_plugins_root):
            diagnostics.append(
                _diagnostic(
                    "root-symlink",
                    "error",
                    "plugin store root must not be a symlink or junction",
                    "user:plugin",
                    expanded_plugins_root,
                )
            )
            plugin_store_spec = None
        else:
            resolved_plugins, plugin_base_diags = _resolve_source_base(
                plugins_root,
                (("user:plugin", ()),),
            )
            diagnostics.extend(plugin_base_diags)
            plugin_store_spec = (
                _SkillRoot("user:plugin", resolved_plugins, ())
                if resolved_plugins is not None
                else None
            )

    project_declarations: ProjectPluginDeclarations | None = None
    if project is not None and project != home:
        project_declarations = load_project_plugin_declarations(
            project,
            trusted=True,
            home_dir=home,
        )
        diagnostics.extend(
            _project_plugin_diagnostic_to_skill(project, item)
            for item in project_declarations.diagnostics
        )

    aliases: dict[str, str] = {}
    for root in project_roots:
        _consume_root(root)

    plugin_short_owners: dict[str, list[str]] = {}
    selected_commands: dict[str, PluginCommandEntry] = {}
    command_limit_reported = False

    def _consume_plugin_results(
        entries: tuple[SkillEntry, ...],
        commands: tuple[PluginCommandEntry, ...],
        plugin_diagnostics: tuple[SkillDiagnostic, ...],
        *,
        source: SkillSource,
    ) -> None:
        nonlocal catalog_limit_reported, command_limit_reported
        diagnostics.extend(plugin_diagnostics)
        for entry in entries:
            catalog_limit_reported = _record_selected_entry(
                entry,
                source=source,
                root_path=entry.root,
                selected=selected,
                aliases={},
                diagnostics=diagnostics,
                catalog_limit_reported=catalog_limit_reported,
            )
            if entry.name in selected and selected[entry.name] is entry and ":" in entry.name:
                _, short_name = entry.name.split(":", 1)
                plugin_short_owners.setdefault(short_name, []).append(entry.name)

        for command in commands:
            if command.name in selected_commands:
                diagnostics.append(
                    _diagnostic(
                        "shadowed",
                        "warning",
                        (
                            f"plugin command {command.name!r} from {command.source} is shadowed by "
                            "another plugin command"
                        ),
                        source,
                        command.path,
                    )
                )
                continue
            if len(selected_commands) >= MAX_CATALOG_COMMANDS:
                if not command_limit_reported:
                    diagnostics.append(
                        _diagnostic(
                            "catalog-limit",
                            "error",
                            (
                                "plugin command catalog exceeds the "
                                f"{MAX_CATALOG_COMMANDS}-command limit"
                            ),
                            source,
                            command.root,
                        )
                    )
                    command_limit_reported = True
                continue
            selected_commands[command.name] = command

    if project is not None and project_declarations is not None and project_declarations.plugins:
        project_entries, project_commands, project_plugin_diags = _scan_project_plugin_components(
            project,
            declarations=project_declarations,
            plugin_store_spec=plugin_store_spec,
            home=home,
            context=context,
        )
        _consume_plugin_results(
            project_entries,
            project_commands,
            project_plugin_diags,
            source="project:plugin",
        )

    for root in user_roots:
        _consume_root(root)

    if plugin_store_spec is not None:
        plugin_entries, plugin_commands, plugin_diagnostics = _scan_plugin_components(
            plugin_store_spec,
            context=context,
            enabled_overrides=(
                project_declarations.enabled_overrides()
                if project_declarations is not None
                else None
            ),
        )
    else:
        plugin_entries, plugin_commands, plugin_diagnostics = (), (), ()
    _consume_plugin_results(
        plugin_entries,
        plugin_commands,
        plugin_diagnostics,
        source="user:plugin",
    )

    for short_name, owners in sorted(plugin_short_owners.items()):
        if len(owners) == 1 and short_name not in selected:
            aliases[short_name] = owners[0]

    shadowed_plugin_names = frozenset(plugin_short_owners)
    for root in package_roots:
        _consume_root(root, shadowed_plugin_names=shadowed_plugin_names)

    # Direct aliases to an existing selection are redundant even in sources
    # where we never follow links. Compare their text only.
    redundant = set()
    for path, target in directory_links.items():
        winner = selected.get(path.name)
        if winner is None or path == winner.root:
            continue
        if target.is_absolute():
            matches = target == winner.root
        else:
            try:
                matches = target == Path(os.path.relpath(winner.root, path.parent))
            except ValueError:  # Relative paths cannot cross Windows drives.
                matches = False
        if matches:
            redundant.add(path)

    return SkillCatalog(
        entries=check_prerequisites(selected[name] for name in sorted(selected)),
        diagnostics=tuple(
            d for d in diagnostics if d.code != "entry-symlink" or d.path not in redundant
        ),
        aliases=tuple(sorted(aliases.items())),
        commands=tuple(selected_commands[name] for name in sorted(selected_commands)),
    )


def _record_selected_entry(
    entry: SkillEntry,
    *,
    source: SkillSource,
    root_path: Path,
    selected: dict[str, SkillEntry],
    aliases: dict[str, str],
    diagnostics: list[SkillDiagnostic],
    catalog_limit_reported: bool,
    shadowed_plugin_names: frozenset[str] = frozenset(),
) -> bool:
    winner = selected.get(entry.name)
    if winner is None and entry.name in aliases:
        winner = selected.get(aliases[entry.name])
    if winner is not None:
        if _same_user_install(winner, entry):
            return catalog_limit_reported
        diagnostics.append(
            _diagnostic(
                "shadowed",
                "warning",
                (
                    f"skill {entry.name!r} from {entry.source} is shadowed by "
                    f"the higher-precedence {winner.source} skill"
                ),
                source,
                entry.directory_link.path if entry.directory_link else entry.root,
            )
        )
        return catalog_limit_reported
    if entry.name in shadowed_plugin_names:
        diagnostics.append(
            _diagnostic(
                "shadowed",
                "warning",
                (
                    f"skill {entry.name!r} from {entry.source} is shadowed by "
                    "higher-precedence user:plugin skills"
                ),
                source,
                entry.root,
            )
        )
        return catalog_limit_reported
    if len(selected) >= MAX_CATALOG_SKILLS:
        if not catalog_limit_reported:
            diagnostics.append(
                _diagnostic(
                    "catalog-limit",
                    "error",
                    f"skill catalog exceeds the {MAX_CATALOG_SKILLS}-skill limit",
                    source,
                    root_path,
                )
            )
            return True
        return catalog_limit_reported
    selected[entry.name] = entry
    return catalog_limit_reported


def _close_opened_root(opened: _OpenedRoot) -> None:
    if opened.fd is not None:
        os.close(opened.fd)
    for guard in opened.guards:
        _close_windows_handle(guard)


def _normalize_plugin_prefix(plugin_name: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", plugin_name.strip().lower()).strip("-")


def _project_plugin_diagnostic_to_skill(
    project_root: Path,
    diagnostic: PluginDiagnostic,
) -> SkillDiagnostic:
    code: SkillDiagnosticCode
    if diagnostic.code == "missing-component-path":
        code = "file-unreadable"
    else:
        code = "invalid-metadata"
    target = project_root / diagnostic.path if diagnostic.path else project_root
    return _diagnostic(
        code,
        "error" if diagnostic.severity == "error" else "warning",
        diagnostic.message,
        "project:plugin",
        target,
    )


def _safe_project_plugin_data_root(
    data_candidate: Path,
    *,
    data_dir: Path,
) -> tuple[Path | None, SkillDiagnostic | None]:
    if _is_link_like(data_dir):
        return None, _diagnostic(
            "root-symlink",
            "error",
            "plugin data directory must not be a symlink or junction",
            "project:plugin",
            data_dir,
        )
    if (
        not data_candidate.is_absolute()
        or ".." in data_candidate.parts
        or data_candidate == data_dir
        or not data_candidate.is_relative_to(data_dir)
    ):
        return None, None
    current = data_dir
    for part in data_candidate.relative_to(data_dir).parts:
        current = current / part
        if _is_link_like(current):
            return None, _diagnostic(
                "root-symlink",
                "error",
                "project plugin data path must not traverse a symlink or junction",
                "project:plugin",
                current,
            )
    return data_candidate, None


def _scan_project_plugin_components(
    project: Path,
    *,
    declarations: ProjectPluginDeclarations,
    plugin_store_spec: _SkillRoot | None,
    home: Path | None,
    context: ToolContext,
) -> tuple[tuple[SkillEntry, ...], tuple[PluginCommandEntry, ...], tuple[SkillDiagnostic, ...]]:
    del home
    if plugin_store_spec is None:
        return (), (), ()
    prefix = plugin_store_spec.base
    for part in plugin_store_spec.components:
        prefix = prefix / part
        if _is_link_like(prefix):
            return (
                (),
                (),
                (
                    _diagnostic(
                        "root-symlink",
                        "error",
                        "plugin store directory must not traverse a symlink or junction",
                        "project:plugin",
                        prefix,
                    ),
                ),
            )
    store = PluginStore(root=plugin_store_spec.path)
    installed_ids: tuple[str, ...] = ()
    try:
        installed_ids = tuple(store.load_installed_plugins().plugins.keys())
    except PluginError:
        installed_ids = ()

    local_plugins, local_diags = resolve_project_local_plugins(
        declarations,
        store=store,
        installed_plugin_ids=installed_ids,
    )
    diagnostics: list[SkillDiagnostic] = [
        _project_plugin_diagnostic_to_skill(project, item) for item in local_diags
    ]
    if not local_plugins:
        return (), (), tuple(diagnostics)

    entries: list[SkillEntry] = []
    commands: list[PluginCommandEntry] = []
    frontmatter_bytes = 0
    inspected_entries = 0
    data_dir_symlink_reported = False

    for local_plugin in local_plugins:
        if not local_plugin.inventory.skills and not local_plugin.inventory.commands:
            continue
        if inspected_entries >= MAX_ROOT_ENTRIES:
            diagnostics.append(
                _diagnostic(
                    "root-entry-limit",
                    "error",
                    f"project plugin entries exceed the {MAX_ROOT_ENTRIES}-entry limit",
                    "project:plugin",
                    project,
                )
            )
            return (), (), tuple(diagnostics)

        plugin_dir = Path(local_plugin.plugin_dir)
        try:
            rel_parts = plugin_dir.relative_to(project).parts
        except ValueError:
            diagnostics.append(
                _diagnostic(
                    "path-escape",
                    "error",
                    f"project plugin path escapes project root: {local_plugin.plugin_id}",
                    "project:plugin",
                    plugin_dir,
                )
            )
            continue

        plugin_base_spec = _SkillRoot("project:plugin", project, rel_parts)
        opened_plugin, open_diag = _open_skill_root(plugin_base_spec)
        if opened_plugin is None:
            if open_diag is not None:
                diagnostics.append(open_diag)
            continue
        _close_opened_root(opened_plugin)

        safe_data_root, data_diag = _safe_project_plugin_data_root(
            Path(local_plugin.data_dir),
            data_dir=store.data_dir,
        )
        if data_diag is not None and not data_dir_symlink_reported:
            diagnostics.append(data_diag)
            data_dir_symlink_reported = True

        (
            plugin_entries,
            plugin_commands,
            consumed,
            inspected_delta,
            plugin_diags,
            aborted_for_limit,
        ) = _scan_plugin_inventory(
            source="project:plugin",
            plugin_name=local_plugin.name,
            plugin_base_spec=plugin_base_spec,
            plugin_root=plugin_dir,
            limit_root=project,
            safe_data_root=safe_data_root,
            skills=local_plugin.inventory.skills,
            commands_paths=local_plugin.inventory.commands,
            context=context,
            frontmatter_budget=MAX_ROOT_FRONTMATTER_BYTES - frontmatter_bytes,
            entry_budget=MAX_ROOT_ENTRIES - inspected_entries,
        )
        frontmatter_bytes += consumed
        inspected_entries += inspected_delta
        diagnostics.extend(plugin_diags)
        if aborted_for_limit or frontmatter_bytes > MAX_ROOT_FRONTMATTER_BYTES:
            return (), (), tuple(diagnostics)
        entries.extend(plugin_entries)
        commands.extend(plugin_commands)

    return tuple(entries), tuple(commands), tuple(diagnostics)


def _scan_plugin_components(
    store_spec: _SkillRoot,
    *,
    context: ToolContext,
    enabled_overrides: Mapping[str, bool] | None = None,
) -> tuple[tuple[SkillEntry, ...], tuple[PluginCommandEntry, ...], tuple[SkillDiagnostic, ...]]:
    installed_candidate = store_spec.path / INSTALLED_FILENAME
    cache_candidate = store_spec.path / CACHE_DIR_NAME
    try:
        store_present = (
            _is_link_like(store_spec.path)
            or _is_link_like(cache_candidate)
            or _is_link_like(installed_candidate)
            or installed_candidate.exists()
        )
    except OSError:
        store_present = True
    if not store_present:
        return (), (), ()

    opened_store, open_diag = _open_skill_root(store_spec)
    if opened_store is None:
        return ((), (), (open_diag,)) if open_diag is not None else ((), (), ())
    _close_opened_root(opened_store)

    store = PluginStore(root=store_spec.path)
    try:
        registry = store.load_installed_plugins()
    except PluginError as exc:
        return (
            (),
            (),
            (
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot read installed plugins registry: {exc}",
                    "user:plugin",
                    store.installed_path,
                ),
            ),
        )

    cache_dir = store.cache_dir
    data_dir = store.data_dir
    if _is_link_like(cache_dir):
        return (
            (),
            (),
            (
                _diagnostic(
                    "root-symlink",
                    "error",
                    "plugin cache directory must not be a symlink or junction",
                    "user:plugin",
                    cache_dir,
                ),
            ),
        )

    entries: list[SkillEntry] = []
    commands: list[PluginCommandEntry] = []
    diagnostics: list[SkillDiagnostic] = []
    frontmatter_bytes = 0
    inspected_entries = 0
    data_dir_symlink = _is_link_like(data_dir)
    data_dir_symlink_reported = False

    overrides = enabled_overrides or {}
    for plugin_id in sorted(registry.plugins):
        record = registry.plugins[plugin_id]
        override = overrides.get(plugin_id.lower())
        effectively_enabled = record.enabled if override is None else override
        if not effectively_enabled or (
            not record.inventory.skills and not record.inventory.commands
        ):
            continue
        if inspected_entries >= MAX_ROOT_ENTRIES:
            diagnostics.append(
                _diagnostic(
                    "root-entry-limit",
                    "error",
                    f"plugin entries exceed the {MAX_ROOT_ENTRIES}-entry limit",
                    "user:plugin",
                    cache_dir,
                )
            )
            return (), (), tuple(diagnostics)

        (
            plugin_entries,
            plugin_commands,
            consumed,
            inspected_delta,
            plugin_diags,
            data_dir_symlink_reported,
            aborted_for_limit,
        ) = _scan_one_plugin(
            record,
            store_spec=store_spec,
            cache_dir=cache_dir,
            data_dir=data_dir,
            data_dir_symlink=data_dir_symlink,
            data_dir_symlink_reported=data_dir_symlink_reported,
            context=context,
            frontmatter_budget=MAX_ROOT_FRONTMATTER_BYTES - frontmatter_bytes,
            entry_budget=MAX_ROOT_ENTRIES - inspected_entries,
        )
        frontmatter_bytes += consumed
        inspected_entries += inspected_delta
        diagnostics.extend(plugin_diags)
        if aborted_for_limit or frontmatter_bytes > MAX_ROOT_FRONTMATTER_BYTES:
            return (), (), tuple(diagnostics)
        entries.extend(plugin_entries)
        commands.extend(plugin_commands)

    return tuple(entries), tuple(commands), tuple(diagnostics)


def _derive_plugin_command_name(prefix: str, normalized_rel_path: str) -> str | None:
    if not normalized_rel_path.endswith(".md"):
        return None
    stem = normalized_rel_path[:-3]
    if stem.startswith("commands/"):
        stem = stem[len("commands/") :]
    cmd_segment = _normalize_plugin_prefix(stem)
    if (
        not cmd_segment
        or len(cmd_segment) > MAX_SKILL_SEGMENT_LENGTH
        or _SKILL_SEGMENT_RE.fullmatch(cmd_segment) is None
    ):
        return None
    return f"{prefix}:{cmd_segment}"


def _scan_one_plugin(
    record: InstalledPluginRecord,
    *,
    store_spec: _SkillRoot,
    cache_dir: Path,
    data_dir: Path,
    data_dir_symlink: bool,
    data_dir_symlink_reported: bool,
    context: ToolContext,
    frontmatter_budget: int,
    entry_budget: int,
) -> tuple[
    tuple[SkillEntry, ...],
    tuple[PluginCommandEntry, ...],
    int,
    int,
    tuple[SkillDiagnostic, ...],
    bool,
    bool,
]:
    prefix = _normalize_plugin_prefix(record.name)
    cache_root = Path(record.cache_path)
    if not prefix or len(prefix) > MAX_SKILL_SEGMENT_LENGTH:
        return (
            (),
            (),
            0,
            1,
            (
                _diagnostic(
                    "invalid-metadata",
                    "error",
                    f"plugin name {record.name!r} cannot form a valid skill prefix",
                    "user:plugin",
                    cache_root,
                ),
            ),
            data_dir_symlink_reported,
            False,
        )

    if (
        not cache_root.is_absolute()
        or ".." in cache_root.parts
        or cache_root == cache_dir
        or not cache_root.is_relative_to(cache_dir)
    ):
        return (
            (),
            (),
            0,
            1,
            (
                _diagnostic(
                    "path-escape",
                    "error",
                    "plugin cache path escapes the plugin cache directory",
                    "user:plugin",
                    cache_root,
                ),
            ),
            data_dir_symlink_reported,
            False,
        )

    cache_rel_parts = cache_root.relative_to(cache_dir).parts
    plugin_cache_spec = _SkillRoot(
        "user:plugin",
        store_spec.base,
        (*store_spec.components, "cache", *cache_rel_parts),
    )
    opened_cache, cache_diag = _open_skill_root(plugin_cache_spec)
    if opened_cache is None:
        if cache_diag is not None:
            return (), (), 0, 1, (cache_diag,), data_dir_symlink_reported, False
        return (
            (),
            (),
            0,
            1,
            (
                _diagnostic(
                    "root-unreadable",
                    "error",
                    "plugin cache directory does not exist",
                    "user:plugin",
                    cache_root,
                ),
            ),
            data_dir_symlink_reported,
            False,
        )
    _close_opened_root(opened_cache)

    diagnostics: list[SkillDiagnostic] = []
    safe_data_root: Path | None = None
    data_candidate = Path(record.data_path)
    if data_dir_symlink:
        if not data_dir_symlink_reported:
            diagnostics.append(
                _diagnostic(
                    "root-symlink",
                    "error",
                    "plugin data directory must not be a symlink or junction",
                    "user:plugin",
                    data_dir,
                )
            )
            data_dir_symlink_reported = True
    elif (
        data_candidate.is_absolute()
        and ".." not in data_candidate.parts
        and data_candidate != data_dir
        and data_candidate.is_relative_to(data_dir)
    ):
        data_rel_parts = data_candidate.relative_to(data_dir).parts
        data_spec = _SkillRoot(
            "user:plugin",
            store_spec.base,
            (*store_spec.components, "data", *data_rel_parts),
        )
        opened_data, data_diag = _open_skill_root(data_spec)
        if opened_data is not None:
            _close_opened_root(opened_data)
            safe_data_root = data_candidate
        elif data_diag is not None and data_diag.code == "root-symlink":
            diagnostics.append(data_diag)

    (
        entries,
        commands,
        consumed_total,
        inspected_count,
        inv_diagnostics,
        aborted,
    ) = _scan_plugin_inventory(
        source="user:plugin",
        plugin_name=record.name,
        plugin_base_spec=plugin_cache_spec,
        plugin_root=cache_root,
        limit_root=cache_dir,
        safe_data_root=safe_data_root,
        skills=record.inventory.skills,
        commands_paths=record.inventory.commands,
        context=context,
        frontmatter_budget=frontmatter_budget,
        entry_budget=entry_budget,
    )
    diagnostics.extend(inv_diagnostics)
    if aborted:
        return (
            (),
            (),
            consumed_total,
            inspected_count,
            tuple(diagnostics),
            data_dir_symlink_reported,
            True,
        )
    return (
        entries,
        commands,
        consumed_total,
        inspected_count,
        tuple(diagnostics),
        data_dir_symlink_reported,
        False,
    )


def _scan_plugin_inventory(
    *,
    source: SkillSource,
    plugin_name: str,
    plugin_base_spec: _SkillRoot,
    plugin_root: Path,
    limit_root: Path,
    safe_data_root: Path | None,
    skills: tuple[str, ...],
    commands_paths: tuple[str, ...],
    context: ToolContext,
    frontmatter_budget: int,
    entry_budget: int,
) -> tuple[
    tuple[SkillEntry, ...],
    tuple[PluginCommandEntry, ...],
    int,
    int,
    tuple[SkillDiagnostic, ...],
    bool,
]:
    prefix = _normalize_plugin_prefix(plugin_name)
    if not prefix or len(prefix) > MAX_SKILL_SEGMENT_LENGTH:
        return (
            (),
            (),
            0,
            1,
            (
                _diagnostic(
                    "invalid-metadata",
                    "error",
                    f"plugin name {plugin_name!r} cannot form a valid skill prefix",
                    source,
                    plugin_root,
                ),
            ),
            False,
        )

    entries: list[SkillEntry] = []
    commands: list[PluginCommandEntry] = []
    diagnostics: list[SkillDiagnostic] = []
    consumed_total = 0
    inspected_count = 0

    for rel_skill in sorted(skills):
        inspected_count += 1
        if inspected_count > entry_budget:
            diagnostics.append(
                _diagnostic(
                    "root-entry-limit",
                    "error",
                    f"plugin entries exceed the {MAX_ROOT_ENTRIES}-entry limit",
                    source,
                    limit_root,
                )
            )
            return (), (), consumed_total, inspected_count, tuple(diagnostics), True
        try:
            normalized = validate_relative_subpath(rel_skill, field_name="skill", allow_dot=True)
        except PluginError as exc:
            diagnostics.append(
                _diagnostic(
                    "path-escape",
                    "error",
                    f"invalid plugin skill path {rel_skill!r}: {exc}",
                    source,
                    plugin_root,
                )
            )
            continue

        parts = () if normalized == "." else PurePosixPath(normalized).parts
        skill_root_spec = _SkillRoot(
            source,
            plugin_base_spec.base,
            (*plugin_base_spec.components, *parts),
        )
        directory_name = prefix if normalized == "." else skill_root_spec.path.name
        try:
            entry, consumed, entry_diags = _read_plugin_skill(
                skill_root_spec,
                directory_name=directory_name,
                name_prefix=prefix,
                plugin_root=plugin_root,
                plugin_data=safe_data_root,
                context=context,
            )
        except (OSError, RuntimeError) as exc:
            diagnostics.append(
                _diagnostic(
                    "file-unreadable",
                    "error",
                    f"cannot inspect plugin skill metadata: {exc}",
                    source,
                    skill_root_spec.path / "SKILL.md",
                )
            )
            continue

        consumed_total += consumed
        if consumed_total > frontmatter_budget:
            diagnostics.append(
                _diagnostic(
                    "root-metadata-limit",
                    "error",
                    (
                        "plugin skills exceed the "
                        f"{MAX_ROOT_FRONTMATTER_BYTES}-byte aggregate frontmatter limit"
                    ),
                    source,
                    plugin_root,
                )
            )
            return (), (), consumed_total, inspected_count, tuple(diagnostics), True
        diagnostics.extend(entry_diags)
        if entry is not None:
            entries.append(entry)

    if prefix == "skill" and commands_paths:
        diagnostics.append(
            _diagnostic(
                "invalid-metadata",
                "error",
                "plugin name 'skill' is reserved and cannot define plugin commands",
                source,
                plugin_root,
            )
        )
    else:
        for rel_command in sorted(commands_paths):
            inspected_count += 1
            if inspected_count > entry_budget:
                diagnostics.append(
                    _diagnostic(
                        "root-entry-limit",
                        "error",
                        f"plugin entries exceed the {MAX_ROOT_ENTRIES}-entry limit",
                        source,
                        limit_root,
                    )
                )
                return (), (), consumed_total, inspected_count, tuple(diagnostics), True
            try:
                normalized = validate_relative_subpath(
                    rel_command, field_name="command", allow_dot=False
                )
            except PluginError as exc:
                diagnostics.append(
                    _diagnostic(
                        "path-escape",
                        "error",
                        f"invalid plugin command path {rel_command!r}: {exc}",
                        source,
                        plugin_root,
                    )
                )
                continue
            if ":" in normalized:
                diagnostics.append(
                    _diagnostic(
                        "path-escape",
                        "error",
                        f"invalid plugin command path {rel_command!r}: path must not contain ':'",
                        source,
                        plugin_root,
                    )
                )
                continue

            canonical_name = _derive_plugin_command_name(prefix, normalized)
            if canonical_name is None:
                diagnostics.append(
                    _diagnostic(
                        "invalid-metadata",
                        "error",
                        f"plugin command path {normalized!r} cannot form a valid command name",
                        source,
                        plugin_root / normalized,
                    )
                )
                continue

            rel_parts = PurePosixPath(normalized).parts
            parent_spec = _SkillRoot(
                source,
                plugin_base_spec.base,
                (*plugin_base_spec.components, *rel_parts[:-1]),
            )
            try:
                command, consumed, cmd_diags = _read_plugin_command(
                    parent_spec,
                    filename=rel_parts[-1],
                    canonical_name=canonical_name,
                    relative_path=normalized,
                    plugin_root=plugin_root,
                    plugin_data=safe_data_root,
                    context=context,
                )
            except (OSError, RuntimeError) as exc:
                diagnostics.append(
                    _diagnostic(
                        "file-unreadable",
                        "error",
                        f"cannot inspect plugin command metadata: {exc}",
                        source,
                        parent_spec.path / rel_parts[-1],
                    )
                )
                continue

            consumed_total += consumed
            if consumed_total > frontmatter_budget:
                diagnostics.append(
                    _diagnostic(
                        "root-metadata-limit",
                        "error",
                        (
                            "plugin commands exceed the "
                            f"{MAX_ROOT_FRONTMATTER_BYTES}-byte aggregate frontmatter limit"
                        ),
                        source,
                        plugin_root,
                    )
                )
                return (), (), consumed_total, inspected_count, tuple(diagnostics), True
            diagnostics.extend(cmd_diags)
            if command is not None:
                commands.append(command)

    return (
        tuple(entries),
        tuple(commands),
        consumed_total,
        inspected_count,
        tuple(diagnostics),
        False,
    )


def _open_and_read_plugin_file(
    dir_spec: _SkillRoot,
    *,
    filename: str,
    plugin_root: Path,
    context: ToolContext,
    missing_dir_message: str,
    missing_file_message: str | None,
    reader: Callable[[int, Path], tuple[_EntryT | None, int, tuple[SkillDiagnostic, ...]]],
) -> tuple[_EntryT | None, int, tuple[SkillDiagnostic, ...]]:
    source = dir_spec.source
    dir_path = dir_spec.path
    target_file = dir_path / filename
    if _is_link_like(dir_path) or _is_link_like(target_file):
        return (
            None,
            0,
            (
                _diagnostic(
                    "entry-symlink",
                    "error",
                    "plugin directories and metadata files must not be symlinks or junctions",
                    source,
                    target_file,
                ),
            ),
        )
    if is_protected_path(target_file, context):
        return (
            None,
            0,
            (
                _diagnostic(
                    "protected-path",
                    "error",
                    "plugin metadata path is protected",
                    source,
                    target_file,
                ),
            ),
        )

    opened_root, open_diagnostic = _open_skill_root(dir_spec)
    if opened_root is None:
        if open_diagnostic is not None:
            return None, 0, (open_diagnostic,)
        return (
            None,
            0,
            (
                _diagnostic(
                    "file-unreadable",
                    "error",
                    missing_dir_message,
                    source,
                    dir_path,
                ),
            ),
        )

    dir_fd = opened_root.fd
    try:
        if dir_fd is None:
            try:
                metadata_fd = _open_path_metadata(target_file)
            except FileNotFoundError:
                if missing_file_message is None:
                    return None, 0, ()
                return (
                    None,
                    0,
                    (
                        _diagnostic(
                            "file-unreadable",
                            "error",
                            missing_file_message,
                            source,
                            target_file,
                        ),
                    ),
                )
            except OSError as exc:
                return _metadata_open_error(source, target_file, exc, filename=filename)
            try:
                resolved_file = _resolved_open_file(metadata_fd, path=target_file)
                escape = _path_escape_diagnostic(
                    resolved_file,
                    resolved_root=plugin_root,
                    source=source,
                    skill_file=target_file,
                )
                if escape is not None:
                    return None, 0, (escape,)
                if is_protected_path(resolved_file, context):
                    return (
                        None,
                        0,
                        (
                            _diagnostic(
                                "protected-path",
                                "error",
                                "opened plugin metadata target is protected",
                                source,
                                target_file,
                            ),
                        ),
                    )
                if not stat.S_ISREG(os.fstat(metadata_fd).st_mode):
                    return (
                        None,
                        0,
                        (
                            _diagnostic(
                                "file-unreadable",
                                "error",
                                f"{filename} is not a regular file",
                                source,
                                target_file,
                            ),
                        ),
                    )
                return reader(metadata_fd, resolved_file.parent)
            finally:
                os.close(metadata_fd)

        identity_error = _skill_directory_identity_error(
            dir_fd,
            skill_root=dir_path,
            source=source,
            skill_file=target_file,
        )
        if identity_error is not None:
            return None, 0, (identity_error,)
        try:
            metadata_fd = _open_relative(
                filename,
                _FILE_FLAGS,
                directory_fd=dir_fd,
                directory_path=dir_path,
            )
        except FileNotFoundError:
            if missing_file_message is None:
                return None, 0, ()
            return (
                None,
                0,
                (
                    _diagnostic(
                        "file-unreadable", "error", missing_file_message, source, target_file
                    ),
                ),
            )
        except OSError as exc:
            return _metadata_open_error(source, target_file, exc)

        try:
            if not stat.S_ISREG(os.fstat(metadata_fd).st_mode):
                return (
                    None,
                    0,
                    (
                        _diagnostic(
                            "file-unreadable",
                            "error",
                            f"{filename} is not a regular file",
                            source,
                            target_file,
                        ),
                    ),
                )
            entry, consumed, diags = reader(metadata_fd, dir_path)
            identity_error = _skill_directory_identity_error(
                dir_fd,
                skill_root=dir_path,
                source=source,
                skill_file=target_file,
            )
            if identity_error is not None:
                return None, consumed, (*diags, identity_error)
            return entry, consumed, diags
        finally:
            os.close(metadata_fd)
    finally:
        if dir_fd is not None:
            os.close(dir_fd)
        for guard in opened_root.guards:
            _close_windows_handle(guard)


def _read_plugin_skill(
    skill_root_spec: _SkillRoot,
    *,
    directory_name: str,
    name_prefix: str,
    plugin_root: Path,
    plugin_data: Path | None,
    context: ToolContext,
) -> tuple[SkillEntry | None, int, tuple[SkillDiagnostic, ...]]:
    skill_file = skill_root_spec.path / "SKILL.md"
    return _open_and_read_plugin_file(
        skill_root_spec,
        filename="SKILL.md",
        plugin_root=plugin_root,
        context=context,
        missing_dir_message="plugin skill directory does not exist",
        missing_file_message=None,
        reader=lambda metadata_fd, resolved_dir: _read_open_metadata(
            metadata_fd,
            source=skill_root_spec.source,
            resolved_skill_root=resolved_dir,
            directory_name=directory_name,
            skill_file=skill_file,
            allow_default_name=True,
            name_prefix=name_prefix,
            plugin_root=plugin_root,
            plugin_data=plugin_data,
        ),
    )


def _read_plugin_command(
    parent_spec: _SkillRoot,
    *,
    filename: str,
    canonical_name: str,
    relative_path: str,
    plugin_root: Path,
    plugin_data: Path | None,
    context: ToolContext,
) -> tuple[PluginCommandEntry | None, int, tuple[SkillDiagnostic, ...]]:
    command_file = parent_spec.path / filename

    def _parse(
        metadata_fd: int,
        _resolved_dir: Path,
    ) -> tuple[PluginCommandEntry | None, int, tuple[SkillDiagnostic, ...]]:
        try:
            entry, consumed, diags = read_plugin_command_metadata(
                metadata_fd,
                canonical_name=canonical_name,
                plugin_root=plugin_root,
                relative_path=relative_path,
                command_file=command_file,
                max_frontmatter_bytes=MAX_FRONTMATTER_BYTES,
                plugin_data=plugin_data,
                source=parent_spec.source,
            )
        except SkillMetadataError as exc:
            return (
                None,
                exc.bytes_read,
                (_diagnostic(exc.code, "error", str(exc), parent_spec.source, command_file),),
            )
        return entry, consumed, diags

    return _open_and_read_plugin_file(
        parent_spec,
        filename=filename,
        plugin_root=plugin_root,
        context=context,
        missing_dir_message="plugin command directory does not exist",
        missing_file_message="plugin command file does not exist",
        reader=_parse,
    )


def _resolve_source_base(
    base: Path,
    specs: tuple[tuple[SkillSource, tuple[str, ...]], ...],
) -> tuple[Path | None, tuple[SkillDiagnostic, ...]]:
    try:
        return base.expanduser().resolve(strict=False), ()
    except (OSError, RuntimeError) as exc:
        message = str(exc) or type(exc).__name__
        return (
            None,
            tuple(
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot resolve skill source base: {message}",
                    source,
                    base.joinpath(*components),
                )
                for source, components in specs
            ),
        )


def _same_user_install(winner: SkillEntry, other: SkillEntry) -> bool:
    if winner.source not in _USER_SOURCES or other.source not in _USER_SOURCES:
        return False
    if winner.directory_link is None and other.directory_link is None:
        return False
    if winner.root == other.root:
        return True
    # Matching descriptions alone don't establish that the instructions or
    # supporting resources agree. Only compare small, single-file installs.
    try:
        original = _single_skill_file(winner)
        return original is not None and original == _single_skill_file(other)
    except OSError:
        return False


def _single_skill_file(entry: SkillEntry) -> bytes | None:
    directory = _open_canonical_base(entry.root)
    try:
        if entry.directory_link is not None:
            opened = os.fstat(directory)
            if not entry.directory_link.matches(opened.st_dev, opened.st_ino):
                return None
        with os.scandir(directory) as files:
            first = next(files, None)
            if first is None or first.name != "SKILL.md" or next(files, None) is not None:
                return None
        fd = os.open("SKILL.md", _FILE_FLAGS, dir_fd=directory)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= _MAX_DUPLICATE_BYTES:
                return None
            data = os.read(fd, info.st_size + 1)
            return data if len(data) == info.st_size else None
        finally:
            os.close(fd)
    finally:
        os.close(directory)


def _direct_link_target(path: Path, target: Path) -> Path | None:
    # Allow leading ../ segments relative to the already verified source root.
    # Collapsing an interior "dir/.." could hide a link in the target path.
    base = path.parent
    parts = target.parts
    while parts and parts[0] == "..":
        base = base.parent
        parts = parts[1:]
    if ".." in parts or target.name != path.name:
        return None
    return base.joinpath(*parts)


def _matching_catalog_root(parent_fd: int, catalog_roots: tuple[Path, ...]) -> Path | None:
    # Different spellings can name the same directory, especially on macOS.
    # Check opened directories without following links in either path.
    parent = os.fstat(parent_fd)
    for path in catalog_roots:
        try:
            fd = _open_canonical_base(path)
        except OSError:
            continue
        try:
            if os.path.samestat(parent, os.fstat(fd)):
                return path
        finally:
            os.close(fd)
    return None


def _read_directory_link(
    root: _SkillRoot,
    root_fd: int | None,
    path: Path,
    context: ToolContext,
    directory_links: list[tuple[Path, Path]],
    catalog_roots: tuple[Path, ...],
) -> tuple[SkillEntry | None, int, tuple[SkillDiagnostic, ...]]:
    def reject(message: str, consumed: int = 0) -> tuple[None, int, tuple[SkillDiagnostic, ...]]:
        return None, consumed, (_diagnostic("entry-symlink", "error", message, root.source, path),)

    try:
        raw = os.readlink(path.name, dir_fd=root_fd) if root_fd is not None else os.readlink(path)
    except OSError:
        return reject("cannot read skill directory link")
    target = Path(raw)
    # Only skipped aliases participate in the final alias filter. A link we
    # actually inspected may have changed after this first read.
    if root.source not in _USER_SOURCES or root_fd is None:
        directory_links.append((path, target))
        return reject("skill directory links are not supported in this source")
    destination = _direct_link_target(path, target)
    if destination is None:
        return reject("link must point directly to a same-name skill directory")
    if matches_protected_pattern(path / "SKILL.md", context.protected_paths):
        return (
            None,
            0,
            (
                _diagnostic(
                    "protected-path", "error", "skill metadata path is protected", root.source, path
                ),
            ),
        )
    try:
        parent_fd = _open_canonical_base(destination.parent)
    except OSError:
        return reject("skill link target is missing, inaccessible or traverses another link")
    try:
        catalog_root = _matching_catalog_root(parent_fd, catalog_roots)
        if catalog_root is not None:
            # Let the actual source supply the entry, including its own limits and
            # protections. The final catalog suppresses only confirmed aliases.
            directory_links.append((path, catalog_root / path.name))
            return reject("link does not point to a selected skill directory")
        entry, consumed, diagnostics = _read_skill_entry(
            _SkillRoot(root.source, destination.parent, ()),
            root_fd=parent_fd,
            resolved_root=destination.parent,
            directory_name=path.name,
            context=context,
            link_path=path,
        )
    finally:
        os.close(parent_fd)
    try:
        unchanged = os.readlink(path.name, dir_fd=root_fd) == raw
    except OSError:
        unchanged = False
    if not unchanged:
        return reject("skill link changed while metadata was read", consumed)
    if entry is None and not consumed and all(d.code == "file-unreadable" for d in diagnostics):
        return reject("skill link target is inaccessible or missing SKILL.md")
    return entry, consumed, diagnostics


def _scan_root(
    root: _SkillRoot, *, context: ToolContext, catalog_roots: tuple[Path, ...] = ()
) -> _RootScan:
    path = root.path
    opened_root, open_diagnostic = _open_skill_root(root)
    if opened_root is None:
        if open_diagnostic is None:
            return _RootScan()
        return _RootScan(diagnostics=(open_diagnostic,))
    root_fd = opened_root.fd

    try:
        try:
            root_names = _bounded_root_names(root_fd, path=path)
        except _RootLimitError as exc:
            return _RootScan(
                diagnostics=(
                    _diagnostic(
                        "root-entry-limit",
                        "error",
                        str(exc),
                        root.source,
                        path,
                    ),
                )
            )
        except OSError as exc:
            return _RootScan(
                diagnostics=(
                    _diagnostic(
                        "root-unreadable",
                        "error",
                        f"cannot scan skill source root: {_os_error_message(exc)}",
                        root.source,
                        path,
                    ),
                )
            )

        # ``root.base`` is canonicalized before roots are constructed. Keep the
        # containment boundary lexical so a later path swap cannot redefine it.
        resolved_root = path
        entries: list[SkillEntry] = []
        diagnostics: list[SkillDiagnostic] = []
        directory_links: list[tuple[Path, Path]] = []
        frontmatter_bytes = 0
        for name, is_directory, is_symlink in root_names:
            candidate = path / name
            if not is_directory and not is_symlink:
                continue
            try:
                if is_symlink:
                    result, consumed, entry_diagnostics = _read_directory_link(
                        root, root_fd, candidate, context, directory_links, catalog_roots
                    )
                else:
                    result, consumed, entry_diagnostics = _read_skill_entry(
                        root,
                        root_fd=root_fd,
                        resolved_root=resolved_root,
                        directory_name=name,
                        context=context,
                    )
            except (OSError, RuntimeError) as exc:
                diagnostics.append(
                    _diagnostic(
                        "file-unreadable",
                        "error",
                        f"cannot inspect skill metadata: {exc}",
                        root.source,
                        candidate / "SKILL.md",
                    )
                )
                continue
            frontmatter_bytes += consumed
            if frontmatter_bytes > MAX_ROOT_FRONTMATTER_BYTES:
                diagnostics.append(
                    _diagnostic(
                        "root-metadata-limit",
                        "error",
                        (
                            "skill source root exceeds the "
                            f"{MAX_ROOT_FRONTMATTER_BYTES}-byte aggregate frontmatter limit"
                        ),
                        root.source,
                        path,
                    )
                )
                return _RootScan(diagnostics=tuple(diagnostics))
            diagnostics.extend(entry_diagnostics)
            if result is not None:
                entries.append(result)
        return _RootScan(tuple(entries), tuple(diagnostics), tuple(directory_links))
    finally:
        if root_fd is not None:
            os.close(root_fd)
        for guard in opened_root.guards:
            _close_windows_handle(guard)


def _open_skill_root(root: _SkillRoot) -> tuple[_OpenedRoot | None, SkillDiagnostic | None]:
    if not _USE_DESCRIPTOR_TRAVERSAL:
        if not _PATH_FALLBACK_SUPPORTED:
            return (
                None,
                _diagnostic(
                    "root-unreadable",
                    "error",
                    "secure skill source traversal is unavailable on this platform",
                    root.source,
                    root.path,
                ),
            )
        return _open_skill_root_by_path(root)

    try:
        current_fd = _open_canonical_base(root.base)
    except FileNotFoundError:
        return None, None
    except OSError as exc:
        return (
            None,
            _diagnostic(
                "root-unreadable",
                "error",
                f"cannot open skill source base: {_os_error_message(exc)}",
                root.source,
                root.base,
            ),
        )

    current_path = root.base
    for component in root.components:
        candidate = current_path / component
        try:
            is_link = _is_link_like(candidate)
        except OSError as exc:
            os.close(current_fd)
            return (
                None,
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot inspect skill source root: {_os_error_message(exc)}",
                    root.source,
                    candidate,
                ),
            )
        if is_link:
            os.close(current_fd)
            return (
                None,
                _diagnostic(
                    "root-symlink",
                    "error",
                    "skill source root components must not be symlinks",
                    root.source,
                    candidate,
                ),
            )
        try:
            next_fd = _open_relative(
                component,
                _DIRECTORY_FLAGS,
                directory_fd=current_fd,
                directory_path=current_path,
            )
        except FileNotFoundError:
            os.close(current_fd)
            return None, None
        except OSError as exc:
            os.close(current_fd)
            code: SkillDiagnosticCode = (
                "root-symlink"
                if exc.errno == errno.ELOOP
                else "root-not-directory"
                if exc.errno == errno.ENOTDIR
                else "root-unreadable"
            )
            return (
                None,
                _diagnostic(
                    code,
                    "error",
                    f"cannot open skill source root: {_os_error_message(exc)}",
                    root.source,
                    candidate,
                ),
            )
        os.close(current_fd)
        current_fd = next_fd
        current_path = candidate
    return _OpenedRoot(current_fd), None


def _open_canonical_base(base: Path) -> int:
    current_path = Path(base.anchor)
    current_fd = os.open(current_path, _DIRECTORY_FLAGS)
    try:
        for component in base.parts[1:]:
            next_fd = _open_relative(
                component,
                _DIRECTORY_FLAGS,
                directory_fd=current_fd,
                directory_path=current_path,
            )
            os.close(current_fd)
            current_fd = next_fd
            current_path /= component
    except BaseException:
        os.close(current_fd)
        raise
    return current_fd


def _open_skill_root_by_path(
    root: _SkillRoot,
) -> tuple[_OpenedRoot | None, SkillDiagnostic | None]:
    if os.name == "nt":
        return _open_windows_skill_root(root)

    current_path = root.base
    try:
        base_stat = current_path.stat()
    except FileNotFoundError:
        return None, None
    except OSError as exc:
        return (
            None,
            _diagnostic(
                "root-unreadable",
                "error",
                f"cannot inspect skill source base: {_os_error_message(exc)}",
                root.source,
                current_path,
            ),
        )
    if not stat.S_ISDIR(base_stat.st_mode):
        return (
            None,
            _diagnostic(
                "root-not-directory",
                "error",
                "skill source base is not a directory",
                root.source,
                current_path,
            ),
        )

    for component in root.components:
        candidate = current_path / component
        try:
            is_link = _is_link_like(candidate)
        except OSError as exc:
            return (
                None,
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot inspect skill source root: {_os_error_message(exc)}",
                    root.source,
                    candidate,
                ),
            )
        if is_link:
            return (
                None,
                _diagnostic(
                    "root-symlink",
                    "error",
                    "skill source root components must not be symlinks or junctions",
                    root.source,
                    candidate,
                ),
            )
        try:
            candidate_stat = candidate.stat(follow_symlinks=False)
        except FileNotFoundError:
            return None, None
        except OSError as exc:
            return (
                None,
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot inspect skill source root: {_os_error_message(exc)}",
                    root.source,
                    candidate,
                ),
            )
        if not stat.S_ISDIR(candidate_stat.st_mode):
            return (
                None,
                _diagnostic(
                    "root-not-directory",
                    "error",
                    "skill source root component is not a directory",
                    root.source,
                    candidate,
                ),
            )
        current_path = candidate
    return _OpenedRoot(None), None


def _open_windows_skill_root(
    root: _SkillRoot,
) -> tuple[_OpenedRoot | None, SkillDiagnostic | None]:
    guards: list[int] = []
    for candidate in _windows_skill_root_paths(root):
        try:
            guard = _open_windows_directory_guard(candidate)
        except FileNotFoundError:
            for opened in guards:
                _close_windows_handle(opened)
            return None, None
        except OSError as exc:
            for opened in guards:
                _close_windows_handle(opened)
            return (
                None,
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot open skill source root: {_os_error_message(exc)}",
                    root.source,
                    candidate,
                ),
            )
        guards.append(guard)

        try:
            is_link = _windows_handle_is_reparse_point(guard, path=candidate)
            resolved = _resolved_windows_handle(guard, path=candidate)
            candidate_stat = candidate.stat(follow_symlinks=False)
        except (OSError, RuntimeError) as exc:
            for opened in guards:
                _close_windows_handle(opened)
            return (
                None,
                _diagnostic(
                    "root-unreadable",
                    "error",
                    f"cannot inspect skill source root: {exc}",
                    root.source,
                    candidate,
                ),
            )
        if is_link or resolved != candidate:
            for opened in guards:
                _close_windows_handle(opened)
            return (
                None,
                _diagnostic(
                    "root-symlink",
                    "error",
                    "skill source root components must not be symlinks or junctions",
                    root.source,
                    candidate,
                ),
            )
        if not stat.S_ISDIR(candidate_stat.st_mode):
            for opened in guards:
                _close_windows_handle(opened)
            return (
                None,
                _diagnostic(
                    "root-not-directory",
                    "error",
                    "skill source root component is not a directory",
                    root.source,
                    candidate,
                ),
            )
    return _OpenedRoot(None, tuple(guards)), None


def _windows_skill_root_paths(root: _SkillRoot) -> tuple[Path, ...]:
    current = Path(root.base.anchor)
    paths = [current]
    for component in (*root.base.parts[1:], *root.components):
        current /= component
        paths.append(current)
    return tuple(paths)


def _bounded_root_names(root_fd: int | None, *, path: Path) -> tuple[tuple[str, bool, bool], ...]:
    entries: list[tuple[str, bool, bool]] = []
    scan_target: int | Path = root_fd if root_fd is not None else path
    with os.scandir(scan_target) as iterator:
        for item in iterator:
            entries.append(
                (
                    item.name,
                    item.is_dir(follow_symlinks=False),
                    item.is_symlink(),
                )
            )
            if len(entries) > MAX_ROOT_ENTRIES:
                raise _RootLimitError(
                    f"skill source root exceeds the {MAX_ROOT_ENTRIES}-entry limit"
                )
    return tuple(sorted(entries, key=lambda item: item[0]))


def _read_skill_entry(
    root: _SkillRoot,
    *,
    root_fd: int | None,
    resolved_root: Path,
    directory_name: str,
    context: ToolContext,
    link_path: Path | None = None,
) -> tuple[SkillEntry | None, int, tuple[SkillDiagnostic, ...]]:
    skill_root = root.path / directory_name
    skill_file = skill_root / "SKILL.md"
    if _is_link_like(skill_root) or _is_link_like(skill_file):
        return (
            None,
            0,
            (
                _diagnostic(
                    "entry-symlink",
                    "error",
                    "skill directories and metadata files must not be symlinks or junctions",
                    root.source,
                    skill_file,
                ),
            ),
        )
    if is_protected_path(skill_file, context):
        return (
            None,
            0,
            (
                _diagnostic(
                    "protected-path",
                    "error",
                    "skill metadata path is protected",
                    root.source,
                    skill_file,
                ),
            ),
        )

    if root_fd is None:
        try:
            skill_guard = _open_path_skill_guard(skill_root)
        except FileNotFoundError:
            return None, 0, ()
        except OSError as exc:
            path_directory_code: SkillDiagnosticCode = (
                "entry-symlink" if exc.errno == errno.ELOOP else "file-unreadable"
            )
            return (
                None,
                0,
                (
                    _diagnostic(
                        path_directory_code,
                        "error",
                        f"cannot open skill directory: {_os_error_message(exc)}",
                        root.source,
                        skill_root,
                    ),
                ),
            )
        try:
            try:
                metadata_fd = _open_path_metadata(skill_file)
            except FileNotFoundError:
                return None, 0, ()
            except OSError as exc:
                return _metadata_open_error(root.source, skill_file, exc)
            try:
                resolved_file = _resolved_open_file(metadata_fd, path=skill_file)
                escape = _path_escape_diagnostic(
                    resolved_file,
                    resolved_root=resolved_root,
                    source=root.source,
                    skill_file=skill_file,
                )
                if escape is not None:
                    return None, 0, (escape,)
                if is_protected_path(resolved_file, context):
                    return (
                        None,
                        0,
                        (
                            _diagnostic(
                                "protected-path",
                                "error",
                                "opened skill metadata target is protected",
                                root.source,
                                skill_file,
                            ),
                        ),
                    )
                return _read_open_metadata(
                    metadata_fd,
                    source=root.source,
                    resolved_skill_root=resolved_file.parent,
                    directory_name=directory_name,
                    skill_file=skill_file,
                )
            finally:
                os.close(metadata_fd)
        finally:
            if skill_guard is not None:
                _close_windows_handle(skill_guard)

    try:
        skill_fd = _open_relative(
            directory_name,
            _DIRECTORY_FLAGS,
            directory_fd=root_fd,
            directory_path=root.path,
        )
    except OSError as exc:
        directory_code: SkillDiagnosticCode = (
            "entry-symlink" if exc.errno in {errno.ELOOP, errno.ENOTDIR} else "file-unreadable"
        )
        return (
            None,
            0,
            (
                _diagnostic(
                    directory_code,
                    "error",
                    f"cannot open skill directory: {_os_error_message(exc)}",
                    root.source,
                    skill_root,
                ),
            ),
        )

    try:
        identity_error = _skill_directory_identity_error(
            skill_fd,
            skill_root=skill_root,
            source=root.source,
            skill_file=skill_file,
        )
        if identity_error is not None:
            return None, 0, (identity_error,)
        try:
            metadata_fd = _open_relative(
                "SKILL.md",
                _FILE_FLAGS,
                directory_fd=skill_fd,
                directory_path=skill_root,
            )
        except FileNotFoundError:
            return None, 0, ()
        except OSError as exc:
            return _metadata_open_error(root.source, skill_file, exc)

        try:
            entry, consumed, diagnostics = _read_open_metadata(
                metadata_fd,
                source=root.source,
                resolved_skill_root=skill_root,
                directory_name=directory_name,
                skill_file=skill_file,
            )
            identity_error = _skill_directory_identity_error(
                skill_fd,
                skill_root=skill_root,
                source=root.source,
                skill_file=skill_file,
            )
            if identity_error is not None:
                return None, consumed, (*diagnostics, identity_error)
            if entry is not None and link_path is not None:
                opened = os.fstat(skill_fd)
                entry = replace(
                    entry,
                    directory_link=SkillDirectoryLink(link_path, opened.st_dev, opened.st_ino),
                )
            return entry, consumed, diagnostics
        finally:
            os.close(metadata_fd)
    finally:
        os.close(skill_fd)


def _read_open_metadata(
    metadata_fd: int,
    *,
    source: SkillSource,
    resolved_skill_root: Path,
    directory_name: str,
    skill_file: Path,
    allow_default_name: bool = False,
    name_prefix: str | None = None,
    plugin_root: Path | None = None,
    plugin_data: Path | None = None,
) -> tuple[SkillEntry | None, int, tuple[SkillDiagnostic, ...]]:
    if not stat.S_ISREG(os.fstat(metadata_fd).st_mode):
        return (
            None,
            0,
            (
                _diagnostic(
                    "file-unreadable",
                    "error",
                    "SKILL.md is not a regular file",
                    source,
                    skill_file,
                ),
            ),
        )
    try:
        entry, consumed, diagnostics = read_skill_metadata(
            metadata_fd,
            source=source,
            skill_root=resolved_skill_root,
            directory_name=directory_name,
            skill_file=skill_file,
            max_frontmatter_bytes=MAX_FRONTMATTER_BYTES,
            allow_default_name=allow_default_name,
            name_prefix=name_prefix,
            plugin_root=plugin_root,
            plugin_data=plugin_data,
        )
    except SkillMetadataError as exc:
        return (
            None,
            exc.bytes_read,
            (
                _diagnostic(
                    exc.code,
                    "error",
                    str(exc),
                    source,
                    skill_file,
                ),
            ),
        )
    return entry, consumed, diagnostics


def _skill_directory_identity_error(
    skill_fd: int,
    *,
    skill_root: Path,
    source: SkillSource,
    skill_file: Path,
) -> SkillDiagnostic | None:
    opened = os.fstat(skill_fd)
    try:
        current = skill_root.stat(follow_symlinks=False)
    except OSError:
        current = None
    if current is not None and stat.S_ISDIR(current.st_mode):
        if (opened.st_dev, opened.st_ino) == (current.st_dev, current.st_ino):
            return None
    return _diagnostic(
        "file-unreadable",
        "error",
        "skill directory changed while metadata was read",
        source,
        skill_file,
    )


def _metadata_open_error(
    source: SkillSource,
    skill_file: Path,
    exc: OSError,
    *,
    filename: str = "SKILL.md",
) -> tuple[None, int, tuple[SkillDiagnostic, ...]]:
    metadata_code: SkillDiagnosticCode = (
        "entry-symlink" if exc.errno == errno.ELOOP else "file-unreadable"
    )
    return (
        None,
        0,
        (
            _diagnostic(
                metadata_code,
                "error",
                f"cannot open {filename}: {_os_error_message(exc)}",
                source,
                skill_file,
            ),
        ),
    )


def _path_escape_diagnostic(
    resolved_file: Path,
    *,
    resolved_root: Path,
    source: SkillSource,
    skill_file: Path,
) -> SkillDiagnostic | None:
    try:
        resolved_file.relative_to(resolved_root)
    except ValueError:
        return _diagnostic(
            "path-escape",
            "error",
            "skill metadata resolves outside its source root",
            source,
            skill_file,
        )
    return None


def _open_path_metadata(path: Path) -> int:
    return _shared_open_path_file(path)


def _open_path_skill_guard(path: Path) -> int | None:
    if os.name != "nt":
        return None
    return _open_windows_skill_directory_guard(path)


def _open_windows_skill_directory_guard(path: Path) -> int:
    handle = _open_windows_directory_guard(path)
    try:
        if _windows_handle_is_reparse_point(handle, path=path):
            raise OSError(errno.ELOOP, "skill directory is a reparse point", path)
        if _resolved_windows_handle(handle, path=path) != path.resolve(strict=False):
            raise OSError(errno.ELOOP, "skill directory changed while opening", path)
    except BaseException:
        _close_windows_handle(handle)
        raise
    return handle


def _open_windows_metadata(path: Path) -> int:
    handle = _open_windows_metadata_handle(path)
    try:
        if _windows_handle_is_reparse_point(handle, path=path):
            raise OSError(errno.ELOOP, "skill metadata is a reparse point", path)
        return _windows_handle_to_fd(handle)
    except BaseException:
        _close_windows_handle(handle)
        raise


def _windows_error(ctypes: Any, error: int, path: Path) -> OSError:
    return skill_filesystem.windows_error(ctypes, error, path)


def _diagnostic(
    code: SkillDiagnosticCode,
    severity: SkillDiagnosticSeverity,
    message: str,
    source: SkillSource,
    path: Path | None,
) -> SkillDiagnostic:
    return SkillDiagnostic(
        code=code,
        severity=severity,
        message=message,
        source=source,
        path=path,
    )


def _os_error_message(exc: OSError) -> str:
    return exc.strerror or type(exc).__name__
