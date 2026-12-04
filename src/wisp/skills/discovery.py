"""Strict, bounded discovery of Agent Skills metadata."""

from __future__ import annotations

import errno
import os
import re
import stat
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Any, TypeVar

from wisp.plugins.manifests import validate_relative_subpath
from wisp.plugins.models import (
    CACHE_DIR_NAME,
    INSTALLED_FILENAME,
    InstalledPluginRecord,
    PluginError,
)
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
    SkillEntry,
    SkillSource,
)
from wisp.tools.context import ToolContext
from wisp.tools.files.paths import is_protected_path

MAX_FRONTMATTER_BYTES = 16 * 1024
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

    pre_plugin_roots: list[_SkillRoot] = []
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
        pre_plugin_roots.extend(
            _SkillRoot(source, project, components) for source, components in project_specs
        )
    if home is not None:
        pre_plugin_roots.extend(
            _SkillRoot(source, home, components) for source, components in home_specs
        )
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
    directory_links: dict[Path, Path] = {}
    catalog_limit_reported = False

    for root in pre_plugin_roots:
        scan = _scan_root(root, context=context)
        directory_links.update(scan.directory_links)
        diagnostics.extend(scan.diagnostics)
        for entry in scan.entries:
            catalog_limit_reported = _record_selected_entry(
                entry,
                source=root.source,
                root_path=root.path,
                selected=selected,
                aliases={},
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

    if plugin_store_spec is not None:
        plugin_entries, plugin_commands, plugin_diagnostics = _scan_plugin_components(
            plugin_store_spec, context=context
        )
    else:
        plugin_entries, plugin_commands, plugin_diagnostics = (), (), ()
    diagnostics.extend(plugin_diagnostics)
    plugin_short_owners: dict[str, list[str]] = {}
    for entry in plugin_entries:
        catalog_limit_reported = _record_selected_entry(
            entry,
            source="user:plugin",
            root_path=entry.root,
            selected=selected,
            aliases={},
            diagnostics=diagnostics,
            catalog_limit_reported=catalog_limit_reported,
        )
        if entry.name in selected and selected[entry.name] is entry and ":" in entry.name:
            _, short_name = entry.name.split(":", 1)
            plugin_short_owners.setdefault(short_name, []).append(entry.name)

    selected_commands: dict[str, PluginCommandEntry] = {}
    command_limit_reported = False
    for command in plugin_commands:
        if command.name in selected_commands:
            diagnostics.append(
                _diagnostic(
                    "shadowed",
                    "warning",
                    (
                        f"plugin command {command.name!r} from {command.source} is shadowed by "
                        "another plugin command"
                    ),
                    "user:plugin",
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
                        f"plugin command catalog exceeds the {MAX_CATALOG_COMMANDS}-command limit",
                        "user:plugin",
                        command.root,
                    )
                )
                command_limit_reported = True
            continue
        selected_commands[command.name] = command

    aliases: dict[str, str] = {}
    for short_name, owners in sorted(plugin_short_owners.items()):
        if len(owners) == 1 and short_name not in selected:
            aliases[short_name] = owners[0]

    shadowed_plugin_names = frozenset(plugin_short_owners)
    for root in package_roots:
        scan = _scan_root(root, context=context)
        directory_links.update(scan.directory_links)
        diagnostics.extend(scan.diagnostics)
        for entry in scan.entries:
            catalog_limit_reported = _record_selected_entry(
                entry,
                source=root.source,
                root_path=root.path,
                selected=selected,
                aliases=aliases,
                shadowed_plugin_names=shadowed_plugin_names,
                diagnostics=diagnostics,
                catalog_limit_reported=catalog_limit_reported,
            )

    # Compare link text only, after precedence and limits have selected the catalog.
    # Never resolve an alias or open metadata through it, even for this comparison.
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
        entries=tuple(selected[name] for name in sorted(selected)),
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
        diagnostics.append(
            _diagnostic(
                "shadowed",
                "warning",
                (
                    f"skill {entry.name!r} from {entry.source} is shadowed by "
                    f"the higher-precedence {winner.source} skill"
                ),
                source,
                entry.root,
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


def _scan_plugin_components(
    store_spec: _SkillRoot,
    *,
    context: ToolContext,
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

    for plugin_id in sorted(registry.plugins):
        record = registry.plugins[plugin_id]
        if not record.enabled or (not record.inventory.skills and not record.inventory.commands):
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

    entries: list[SkillEntry] = []
    commands: list[PluginCommandEntry] = []
    consumed_total = 0
    inspected_count = 0

    for rel_skill in sorted(record.inventory.skills):
        inspected_count += 1
        if inspected_count > entry_budget:
            diagnostics.append(
                _diagnostic(
                    "root-entry-limit",
                    "error",
                    f"plugin entries exceed the {MAX_ROOT_ENTRIES}-entry limit",
                    "user:plugin",
                    cache_dir,
                )
            )
            return (
                (),
                (),
                consumed_total,
                inspected_count,
                tuple(diagnostics),
                data_dir_symlink_reported,
                True,
            )
        try:
            normalized = validate_relative_subpath(rel_skill, field_name="skill", allow_dot=True)
        except PluginError as exc:
            diagnostics.append(
                _diagnostic(
                    "path-escape",
                    "error",
                    f"invalid plugin skill path {rel_skill!r}: {exc}",
                    "user:plugin",
                    cache_root,
                )
            )
            continue

        parts = () if normalized == "." else PurePosixPath(normalized).parts
        skill_root_spec = _SkillRoot(
            "user:plugin",
            store_spec.base,
            (*store_spec.components, "cache", *cache_rel_parts, *parts),
        )
        directory_name = prefix if normalized == "." else skill_root_spec.path.name
        try:
            entry, consumed, entry_diags = _read_plugin_skill(
                skill_root_spec,
                directory_name=directory_name,
                name_prefix=prefix,
                plugin_root=cache_root,
                plugin_data=safe_data_root,
                context=context,
            )
        except (OSError, RuntimeError) as exc:
            diagnostics.append(
                _diagnostic(
                    "file-unreadable",
                    "error",
                    f"cannot inspect plugin skill metadata: {exc}",
                    "user:plugin",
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
                    "user:plugin",
                    cache_root,
                )
            )
            return (
                (),
                (),
                consumed_total,
                inspected_count,
                tuple(diagnostics),
                data_dir_symlink_reported,
                True,
            )
        diagnostics.extend(entry_diags)
        if entry is not None:
            entries.append(entry)

    if prefix == "skill" and record.inventory.commands:
        diagnostics.append(
            _diagnostic(
                "invalid-metadata",
                "error",
                "plugin name 'skill' is reserved and cannot define plugin commands",
                "user:plugin",
                cache_root,
            )
        )
    else:
        for rel_command in sorted(record.inventory.commands):
            inspected_count += 1
            if inspected_count > entry_budget:
                diagnostics.append(
                    _diagnostic(
                        "root-entry-limit",
                        "error",
                        f"plugin entries exceed the {MAX_ROOT_ENTRIES}-entry limit",
                        "user:plugin",
                        cache_dir,
                    )
                )
                return (
                    (),
                    (),
                    consumed_total,
                    inspected_count,
                    tuple(diagnostics),
                    data_dir_symlink_reported,
                    True,
                )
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
                        "user:plugin",
                        cache_root,
                    )
                )
                continue
            if ":" in normalized:
                diagnostics.append(
                    _diagnostic(
                        "path-escape",
                        "error",
                        f"invalid plugin command path {rel_command!r}: path must not contain ':'",
                        "user:plugin",
                        cache_root,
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
                        "user:plugin",
                        cache_root / normalized,
                    )
                )
                continue

            rel_parts = PurePosixPath(normalized).parts
            parent_spec = _SkillRoot(
                "user:plugin",
                store_spec.base,
                (*store_spec.components, "cache", *cache_rel_parts, *rel_parts[:-1]),
            )
            try:
                command, consumed, cmd_diags = _read_plugin_command(
                    parent_spec,
                    filename=rel_parts[-1],
                    canonical_name=canonical_name,
                    relative_path=normalized,
                    plugin_root=cache_root,
                    plugin_data=safe_data_root,
                    context=context,
                )
            except (OSError, RuntimeError) as exc:
                diagnostics.append(
                    _diagnostic(
                        "file-unreadable",
                        "error",
                        f"cannot inspect plugin command metadata: {exc}",
                        "user:plugin",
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
                        "user:plugin",
                        cache_root,
                    )
                )
                return (
                    (),
                    (),
                    consumed_total,
                    inspected_count,
                    tuple(diagnostics),
                    data_dir_symlink_reported,
                    True,
                )
            diagnostics.extend(cmd_diags)
            if command is not None:
                commands.append(command)

    return (
        tuple(entries),
        tuple(commands),
        consumed_total,
        inspected_count,
        tuple(diagnostics),
        data_dir_symlink_reported,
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
                    "user:plugin",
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
                    "user:plugin",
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
                    "user:plugin",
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
                            "user:plugin",
                            target_file,
                        ),
                    ),
                )
            except OSError as exc:
                return _metadata_open_error("user:plugin", target_file, exc, filename=filename)
            try:
                resolved_file = _resolved_open_file(metadata_fd, path=target_file)
                escape = _path_escape_diagnostic(
                    resolved_file,
                    resolved_root=plugin_root,
                    source="user:plugin",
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
                                "user:plugin",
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
                                "user:plugin",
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
            source="user:plugin",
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
                        "file-unreadable", "error", missing_file_message, "user:plugin", target_file
                    ),
                ),
            )
        except OSError as exc:
            return _metadata_open_error("user:plugin", target_file, exc)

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
                            "user:plugin",
                            target_file,
                        ),
                    ),
                )
            entry, consumed, diags = reader(metadata_fd, dir_path)
            identity_error = _skill_directory_identity_error(
                dir_fd,
                skill_root=dir_path,
                source="user:plugin",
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
            source="user:plugin",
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
            )
        except SkillMetadataError as exc:
            return (
                None,
                exc.bytes_read,
                (_diagnostic(exc.code, "error", str(exc), "user:plugin", command_file),),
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


def _scan_root(root: _SkillRoot, *, context: ToolContext) -> _RootScan:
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
            if is_symlink:
                try:
                    target = (
                        os.readlink(name, dir_fd=root_fd)
                        if root_fd is not None
                        else os.readlink(candidate)
                    )
                except OSError:
                    pass  # An unreadable or replaced link keeps its diagnostic.
                else:
                    directory_links.append((candidate, Path(target)))
                diagnostics.append(
                    _diagnostic(
                        "entry-symlink",
                        "error",
                        "skill directory must not be a symlink",
                        root.source,
                        candidate,
                    )
                )
                continue
            if not is_directory:
                continue
            try:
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
