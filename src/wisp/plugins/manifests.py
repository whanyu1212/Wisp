"""Manifest parsing, path containment, variable substitution, and component inventory."""

from __future__ import annotations

import json
import os
import re
import stat
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

from wisp.plugins.models import (
    MAX_MANIFEST_BYTES,
    MAX_MARKETPLACE_PLUGINS,
    MAX_PLUGIN_DEPTH,
    MarketplaceManifest,
    MarketplacePluginEntry,
    PluginComponentInventory,
    PluginDiagnostic,
    PluginManifest,
    PluginSecurityError,
    PluginSourceSpec,
    PluginValidationError,
)

PRIMARY_MARKETPLACE_MANIFEST = ".claude-plugin/marketplace.json"
FALLBACK_MARKETPLACE_MANIFEST = ".agents/plugins/marketplace.json"
PLUGIN_MANIFEST_PATH = ".claude-plugin/plugin.json"

_IDENTIFIER_PATTERN = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_GITHUB_REPO_PATTERN = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$")
_SHA_PATTERN = re.compile(r"^[0-9a-fA-F]{40}$")
_DRIVE_PREFIX_PATTERN = re.compile(r"^[A-Za-z]:")
_SCP_GIT_URL_PATTERN = re.compile(r"^[A-Za-z0-9._-]+@[A-Za-z0-9][A-Za-z0-9.-]*:[^\s]+$")
_URL_USERINFO_PATTERN = re.compile(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([^/@\s]+)@")
_VAR_PATTERN = re.compile(r"\$\{(CLAUDE_PLUGIN_ROOT|CLAUDE_PLUGIN_DATA|CLAUDE_PROJECT_DIR)\}")
_WINDOWS_RESERVED_NAMES = frozenset(
    {
        "CON",
        "PRN",
        "AUX",
        "NUL",
        *(f"COM{i}" for i in range(1, 10)),
        *(f"LPT{i}" for i in range(1, 10)),
    }
)
_READ_FILE_FLAGS = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)


def is_link_like(path: Path) -> bool:
    """Return whether ``path`` is a symbolic link or Windows directory junction."""

    if path.is_symlink():
        return True
    if sys.platform != "win32":
        return False
    if sys.version_info >= (3, 12):
        try:
            return path.is_junction()
        except OSError:
            return False
    try:
        reparse_tag = getattr(path.lstat(), "st_reparse_tag", 0)
        return bool(reparse_tag == getattr(stat, "IO_REPARSE_TAG_MOUNT_POINT", 0xA0000003))
    except (OSError, ValueError):
        return False


def validate_plugin_identifier(value: object, *, kind: str) -> str:
    """Validate a marketplace or plugin identifier for safe path and key usage.

    Args:
        value (object): Candidate identifier value.
        kind (str): Human-readable kind label for error messages.

    Returns:
        str: Validated identifier string.

    Raises:
        PluginValidationError: If the identifier is malformed, empty, or reserved.
    """

    if not isinstance(value, str):
        raise PluginValidationError(f"{kind} name must be a string")
    candidate = value.strip()
    if not candidate:
        raise PluginValidationError(f"{kind} name must not be empty")
    if len(candidate) > 64:
        raise PluginValidationError(f"{kind} name {candidate!r} exceeds 64 characters")
    if ".." in candidate or candidate.endswith("."):
        raise PluginValidationError(f"{kind} name {candidate!r} contains disallowed dots")
    if not _IDENTIFIER_PATTERN.fullmatch(candidate):
        raise PluginValidationError(
            f"{kind} name {candidate!r} must match {_IDENTIFIER_PATTERN.pattern}"
        )
    stem = candidate.split(".", 1)[0].upper()
    if stem in _WINDOWS_RESERVED_NAMES:
        raise PluginValidationError(f"{kind} name {candidate!r} uses a reserved device name")
    return candidate


def validate_relative_subpath(
    raw: object,
    *,
    field_name: str,
    allow_dot: bool = True,
) -> str:
    """Validate and normalize a relative POSIX subpath inside a repository or plugin.

    Args:
        raw (object): Raw path value from a manifest.
        field_name (str): Manifest field name for diagnostics.
        allow_dot (bool): Whether ``"."`` is allowed as the normalized result.

    Returns:
        str: Normalized relative POSIX path (never empty, absolute, or escaping).

    Raises:
        PluginValidationError: If the value is not a non-empty string or ``"."`` is disallowed.
        PluginSecurityError: If control characters, backslashes, drive prefixes,
            leading slashes, or ``..`` traversal segments are present.
    """

    if not isinstance(raw, str):
        raise PluginValidationError(f"{field_name} must be a string path")
    if not raw or not raw.strip():
        raise PluginValidationError(f"{field_name} must not be empty")
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in raw):
        raise PluginSecurityError(f"{field_name} contains disallowed control characters")
    if "\\" in raw:
        raise PluginSecurityError(f"{field_name} must use POSIX '/' separators: {raw!r}")
    if raw.startswith("/") or _DRIVE_PREFIX_PATTERN.match(raw):
        raise PluginSecurityError(f"{field_name} must be a relative path: {raw!r}")

    parts = raw.split("/")
    cleaned: list[str] = []
    for part in parts:
        if part == "..":
            raise PluginSecurityError(f"{field_name} contains path traversal '..': {raw!r}")
        if part in {"", "."}:
            continue
        cleaned.append(part)

    if not cleaned:
        if allow_dot:
            return "."
        raise PluginValidationError(f"{field_name} must name a subdirectory or file, not '.'")
    return "/".join(cleaned)


def resolve_contained_path(root: Path, rel_path: str, *, field_name: str) -> Path:
    """Resolve ``rel_path`` beneath ``root`` while rejecting symlinks and escapes.

    Args:
        root (Path): Trusted directory root.
        rel_path (str): Relative POSIX subpath to resolve.
        field_name (str): Field name for error context.

    Returns:
        Path: Resolved path verified to lie inside ``root`` with no symlink hops.

    Raises:
        PluginSecurityError: If any component is a symlink/junction or escapes ``root``.
        PluginValidationError: If ``root`` does not exist or ``rel_path`` is invalid.
    """

    normalized = validate_relative_subpath(rel_path, field_name=field_name, allow_dot=True)
    if is_link_like(root):
        raise PluginSecurityError(f"{field_name} root must not be a symlink: {root}")
    try:
        root_resolved = root.resolve(strict=True)
    except OSError as exc:
        raise PluginValidationError(f"{field_name} root does not exist: {root}") from exc
    if not root_resolved.is_dir():
        raise PluginValidationError(f"{field_name} root is not a directory: {root}")

    if normalized == ".":
        return root_resolved

    current = root
    for segment in normalized.split("/"):
        current = current / segment
        if is_link_like(current):
            raise PluginSecurityError(
                f"{field_name} refuses symlink component {current.name!r} inside {root}"
            )

    resolved = current.resolve(strict=False)
    if not resolved.is_relative_to(root_resolved):
        raise PluginSecurityError(f"{field_name} escapes root directory: {rel_path!r}")
    return resolved


def validate_git_ref(ref: object, *, field_name: str = "ref") -> str:
    """Validate a git branch or tag name against option injection and invalid syntax."""

    if not isinstance(ref, str) or not ref.strip():
        raise PluginValidationError(f"{field_name} must be a non-empty string")
    if ref != ref.strip():
        raise PluginValidationError(f"{field_name} must not have leading or trailing whitespace")
    if ref.startswith("-"):
        raise PluginSecurityError(f"{field_name} must not start with '-': {ref!r}")
    if any(ord(ch) <= 32 or ord(ch) == 127 for ch in ref):
        raise PluginSecurityError(f"{field_name} contains whitespace or control characters")
    if ".." in ref or "@{" in ref or "\\" in ref or any(ch in ref for ch in "~^:?*["):
        raise PluginValidationError(f"{field_name} contains invalid git ref syntax: {ref!r}")
    return ref


def validate_git_sha(sha: object, *, field_name: str = "sha") -> str:
    """Validate and normalize a full 40-character hexadecimal git commit SHA."""

    if not isinstance(sha, str) or not _SHA_PATTERN.fullmatch(sha):
        raise PluginValidationError(f"{field_name} must be a 40-character hex commit SHA")
    return sha.lower()


def redact_url_credentials(text: str) -> str:
    """Redact userinfo (tokens or passwords) embedded in git URLs."""

    return _URL_USERINFO_PATTERN.sub(r"\1<redacted>@", text)


def validate_git_url(url: object, *, allow_local: bool = False, field_name: str = "url") -> str:
    """Validate a remote (or optionally local) git repository URL.

    Args:
        url (object): Candidate repository URL.
        allow_local (bool): Whether ``file://`` URLs are permitted.
        field_name (str): Field name for error messages.

    Returns:
        str: Validated URL string.

    Raises:
        PluginValidationError: If the URL scheme or format is unsupported.
        PluginSecurityError: If option injection or unsafe transport schemes are used.
    """

    if not isinstance(url, str) or not url.strip():
        raise PluginValidationError(f"{field_name} must be a non-empty string")
    if url != url.strip():
        raise PluginValidationError(f"{field_name} must not have leading or trailing whitespace")
    if url.startswith("-"):
        raise PluginSecurityError(
            f"{field_name} must not start with '-': {redact_url_credentials(url)!r}"
        )
    if any(ord(ch) <= 32 or ord(ch) == 127 for ch in url):
        raise PluginSecurityError(f"{field_name} contains whitespace or control characters")

    lower = url.lower()
    if lower.startswith(("ext::", "fd::")):
        raise PluginSecurityError(
            f"{field_name} uses a disallowed git transport: {redact_url_credentials(url)!r}"
        )
    if lower.startswith(("https://", "ssh://")):
        parsed = urlparse(url)
        host = parsed.hostname or ""
        if not host or host.startswith("-"):
            raise PluginValidationError(
                f"{field_name} must contain a valid hostname: {redact_url_credentials(url)!r}"
            )
        if not parsed.path or parsed.path == "/":
            raise PluginValidationError(
                f"{field_name} must include a repository path: {redact_url_credentials(url)!r}"
            )
        return url
    if allow_local and lower.startswith("file://"):
        parsed = urlparse(url)
        if parsed.netloc not in {"", "localhost"} or not parsed.path:
            raise PluginValidationError(
                f"{field_name} must use a valid local file:// path: {redact_url_credentials(url)!r}"
            )
        return url
    if _SCP_GIT_URL_PATTERN.fullmatch(url):
        _, _, rest = url.partition("@")
        host, _, path = rest.partition(":")
        if not host or host.startswith("-") or not path:
            raise PluginValidationError(
                f"{field_name} must contain a valid host and path: {redact_url_credentials(url)!r}"
            )
        return url
    raise PluginValidationError(
        f"{field_name} must use https://, ssh://, or git@host:path syntax: "
        f"{redact_url_credentials(url)!r}"
    )


def validate_github_repo(repo: object, *, field_name: str = "repo") -> str:
    """Validate a GitHub ``owner/repo`` slug."""

    if not isinstance(repo, str) or not _GITHUB_REPO_PATTERN.fullmatch(repo):
        raise PluginValidationError(f"{field_name} must be in 'owner/repo' format: {repo!r}")
    owner, name = repo.split("/", 1)
    if owner in {".", ".."} or name in {".", ".."} or owner.startswith("-") or name.startswith("-"):
        raise PluginValidationError(f"{field_name} contains invalid segments: {repo!r}")
    return repo


def substitute_plugin_variables(
    text: str,
    *,
    plugin_root: Path,
    plugin_data: Path,
    project_dir: Path | None = None,
) -> str:
    """Substitute Claude plugin environment variables in ``text`` in one pass.

    ``${CLAUDE_PLUGIN_ROOT}`` and ``${CLAUDE_PLUGIN_DATA}`` are always expanded.
    ``${CLAUDE_PROJECT_DIR}`` is expanded when ``project_dir`` is supplied and
    preserved untouched when ``project_dir`` is ``None``.
    """

    replacements: dict[str, str] = {
        "CLAUDE_PLUGIN_ROOT": str(plugin_root),
        "CLAUDE_PLUGIN_DATA": str(plugin_data),
    }
    if project_dir is not None:
        replacements["CLAUDE_PROJECT_DIR"] = str(project_dir)

    def _replace(match: re.Match[str]) -> str:
        name = match.group(1)
        return replacements.get(name, match.group(0))

    return _VAR_PATTERN.sub(_replace, text)


def substitute_plugin_variables_in_value(
    value: Any,
    *,
    plugin_root: Path,
    plugin_data: Path,
    project_dir: Path | None = None,
) -> Any:
    """Recursively expand plugin variables across nested strings, lists, and dicts."""

    if isinstance(value, str):
        return substitute_plugin_variables(
            value,
            plugin_root=plugin_root,
            plugin_data=plugin_data,
            project_dir=project_dir,
        )
    if isinstance(value, list):
        return [
            substitute_plugin_variables_in_value(
                item,
                plugin_root=plugin_root,
                plugin_data=plugin_data,
                project_dir=project_dir,
            )
            for item in value
        ]
    if isinstance(value, Mapping):
        return {
            key: substitute_plugin_variables_in_value(
                item,
                plugin_root=plugin_root,
                plugin_data=plugin_data,
                project_dir=project_dir,
            )
            for key, item in value.items()
        }
    return value


def load_marketplace_manifest(marketplace_root: Path) -> MarketplaceManifest:
    """Parse and validate a marketplace manifest inside ``marketplace_root``.

    Prefers ``.claude-plugin/marketplace.json`` and falls back to
    ``.agents/plugins/marketplace.json``.
    """

    diagnostics: list[PluginDiagnostic] = []
    primary = resolve_contained_path(
        marketplace_root,
        PRIMARY_MARKETPLACE_MANIFEST,
        field_name="marketplace manifest",
    )
    if primary.exists():
        manifest_rel = PRIMARY_MARKETPLACE_MANIFEST
        manifest_path = primary
    else:
        fallback = resolve_contained_path(
            marketplace_root,
            FALLBACK_MARKETPLACE_MANIFEST,
            field_name="marketplace manifest",
        )
        if not fallback.exists():
            raise PluginValidationError(
                f"Marketplace manifest not found at {PRIMARY_MARKETPLACE_MANIFEST!r} "
                f"or {FALLBACK_MARKETPLACE_MANIFEST!r}"
            )
        manifest_rel = FALLBACK_MARKETPLACE_MANIFEST
        manifest_path = fallback
        diagnostics.append(
            PluginDiagnostic(
                code="fallback-manifest",
                severity="info",
                message=(
                    f"Loaded fallback marketplace manifest from {FALLBACK_MARKETPLACE_MANIFEST}"
                ),
                path=FALLBACK_MARKETPLACE_MANIFEST,
            )
        )

    data = _read_bounded_json(manifest_path, field_name=manifest_rel)
    name = validate_plugin_identifier(data.get("name"), kind="marketplace")

    metadata = data.get("metadata")
    plugin_root: str | None = None
    metadata_description = ""
    metadata_version: str | None = None
    if metadata is not None:
        if not isinstance(metadata, Mapping):
            raise PluginValidationError("marketplace metadata must be an object")
        raw_root = metadata.get("pluginRoot")
        if raw_root is not None:
            plugin_root = validate_relative_subpath(raw_root, field_name="metadata.pluginRoot")
        if isinstance(metadata.get("description"), str):
            metadata_description = metadata["description"]
        if isinstance(metadata.get("version"), str):
            metadata_version = metadata["version"]

    raw_plugins = data.get("plugins")
    if not isinstance(raw_plugins, list):
        raise PluginValidationError("marketplace manifest 'plugins' must be a list")
    if len(raw_plugins) > MAX_MARKETPLACE_PLUGINS:
        raise PluginSecurityError(
            f"marketplace declares {len(raw_plugins)} plugins, exceeding {MAX_MARKETPLACE_PLUGINS}"
        )

    entries: list[MarketplacePluginEntry] = []
    seen_names: set[str] = set()
    for index, raw_entry in enumerate(raw_plugins):
        entry = _parse_marketplace_plugin_entry(
            raw_entry,
            index=index,
            plugin_root=plugin_root,
        )
        folded = entry.name.lower()
        if folded in seen_names:
            raise PluginValidationError(f"Duplicate plugin name in marketplace: {entry.name!r}")
        seen_names.add(folded)
        entries.append(entry)

    description = _optional_str(data.get("description")) or metadata_description
    version = _optional_str(data.get("version")) or metadata_version
    owner = _parse_person_field(data.get("owner"), field_name="owner")

    return MarketplaceManifest(
        name=name,
        description=description,
        owner=owner,
        version=version,
        plugin_root=plugin_root,
        manifest_path=manifest_rel,
        plugins=tuple(entries),
        diagnostics=tuple(diagnostics),
    )


def load_plugin_manifest(plugin_root: Path) -> PluginManifest | None:
    """Parse ``.claude-plugin/plugin.json`` inside ``plugin_root`` if present."""

    manifest_path = resolve_contained_path(
        plugin_root,
        PLUGIN_MANIFEST_PATH,
        field_name="plugin manifest",
    )
    if not manifest_path.exists():
        return None
    data = _read_bounded_json(manifest_path, field_name=PLUGIN_MANIFEST_PATH)
    name = validate_plugin_identifier(data.get("name"), kind="plugin")
    components = _parse_component_fields(data, scope="plugin.json")
    return PluginManifest(
        name=name,
        version=_optional_str(data.get("version")),
        description=_optional_str(data.get("description")) or "",
        author=_parse_person_field(data.get("author"), field_name="author"),
        homepage=_optional_str(data.get("homepage")),
        repository=_optional_str(data.get("repository")),
        license=_optional_str(data.get("license")),
        keywords=_parse_string_tuple(data.get("keywords"), field_name="keywords"),
        skills=components.skills,
        commands=components.commands,
        agents=components.agents,
        hooks_paths=components.hooks_paths,
        has_inline_hooks=components.has_inline_hooks,
        mcp_servers_files=components.mcp_servers_files,
        inline_mcp_servers=components.inline_mcp_servers,
        lsp_servers_files=components.lsp_servers_files,
        has_inline_lsp_servers=components.has_inline_lsp_servers,
    )


def inventory_plugin(
    plugin_root: Path,
    *,
    marketplace_entry: MarketplacePluginEntry | None = None,
) -> tuple[PluginManifest | None, PluginComponentInventory]:
    """Validate strictness and inventory portable and unsupported plugin components.

    Args:
        plugin_root (Path): Materialized or local root directory for the plugin.
        marketplace_entry (MarketplacePluginEntry | None): Optional marketplace entry
            that supplies ``strict`` semantics and inline component declarations.

    Returns:
        tuple[PluginManifest | None, PluginComponentInventory]: The parsed
            ``plugin.json`` manifest (when present) and component inventory.

    Raises:
        PluginValidationError: If ``strict`` is true and ``plugin.json`` is missing,
            or if manifest contents are invalid.
        PluginSecurityError: If any component path escapes ``plugin_root`` or uses symlinks.
    """

    manifest = load_plugin_manifest(plugin_root)
    strict = True if marketplace_entry is None else marketplace_entry.strict
    if strict and manifest is None:
        raise PluginValidationError(
            f"Plugin at {plugin_root} is missing required {PLUGIN_MANIFEST_PATH!r}"
        )

    diagnostics: list[PluginDiagnostic] = []
    declared = _effective_component_declarations(manifest, marketplace_entry, strict=strict)

    skills = _discover_skills(plugin_root, declared.skills, diagnostics)
    commands = _discover_commands(plugin_root, declared.commands, diagnostics)
    mcp_files, mcp_names = _discover_mcp_servers(
        plugin_root,
        declared.mcp_servers_files,
        declared.inline_mcp_servers,
        diagnostics,
    )
    hooks = _discover_unsupported_hooks(
        plugin_root, declared.hooks_paths, declared.has_inline_hooks, diagnostics
    )
    agents = _discover_unsupported_agents(plugin_root, declared.agents, diagnostics)
    lsp = _discover_unsupported_lsp(
        plugin_root, declared.lsp_servers_files, declared.has_inline_lsp_servers, diagnostics
    )

    inventory = PluginComponentInventory(
        skills=skills,
        commands=commands,
        mcp_config_files=mcp_files,
        mcp_server_names=mcp_names,
        inline_mcp_servers=declared.inline_mcp_servers,
        unsupported_hooks=hooks,
        unsupported_agents=agents,
        unsupported_lsp=lsp,
        diagnostics=tuple(diagnostics),
    )
    return manifest, inventory


def _effective_component_declarations(
    manifest: PluginManifest | None,
    marketplace_entry: MarketplacePluginEntry | None,
    *,
    strict: bool,
) -> _ParsedComponents:
    entry = marketplace_entry if (marketplace_entry is not None and not strict) else None
    inline_mcp: dict[str, dict[str, Any]] = {}
    if manifest is not None:
        inline_mcp.update(manifest.inline_mcp_servers)
    if entry is not None:
        inline_mcp.update(entry.inline_mcp_servers)

    return _ParsedComponents(
        skills=_merge_paths(
            manifest.skills if manifest else (),
            entry.skills if entry else (),
        ),
        commands=_merge_paths(
            manifest.commands if manifest else (),
            entry.commands if entry else (),
        ),
        agents=_merge_paths(
            manifest.agents if manifest else (),
            entry.agents if entry else (),
        ),
        hooks_paths=_merge_paths(
            manifest.hooks_paths if manifest else (),
            entry.hooks_paths if entry else (),
        ),
        has_inline_hooks=bool(
            (manifest and manifest.has_inline_hooks) or (entry and entry.has_inline_hooks)
        ),
        mcp_servers_files=_merge_paths(
            manifest.mcp_servers_files if manifest else (),
            entry.mcp_servers_files if entry else (),
        ),
        inline_mcp_servers=inline_mcp,
        lsp_servers_files=_merge_paths(
            manifest.lsp_servers_files if manifest else (),
            entry.lsp_servers_files if entry else (),
        ),
        has_inline_lsp_servers=bool(
            (manifest and manifest.has_inline_lsp_servers)
            or (entry and entry.has_inline_lsp_servers)
        ),
    )


def _read_bounded_json(path: Path, *, field_name: str) -> dict[str, Any]:
    if is_link_like(path):
        raise PluginSecurityError(f"{field_name} must not be a symlink: {path}")
    try:
        fd = os.open(path, _READ_FILE_FLAGS)
    except FileNotFoundError as exc:
        raise PluginValidationError(f"{field_name} does not exist: {path}") from exc
    except OSError as exc:
        raise PluginSecurityError(f"Could not safely open {field_name}: {exc}") from exc

    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise PluginSecurityError(f"{field_name} is not a regular file: {path}")
        if info.st_size > MAX_MANIFEST_BYTES:
            raise PluginSecurityError(
                f"{field_name} exceeds maximum manifest size ({MAX_MANIFEST_BYTES} bytes)"
            )
        chunks: list[bytes] = []
        remaining = MAX_MANIFEST_BYTES + 1
        while remaining > 0:
            chunk = os.read(fd, min(65536, remaining))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        raw_bytes = b"".join(chunks)
        if len(raw_bytes) > MAX_MANIFEST_BYTES:
            raise PluginSecurityError(
                f"{field_name} exceeds maximum manifest size ({MAX_MANIFEST_BYTES} bytes)"
            )
    finally:
        os.close(fd)

    try:
        parsed = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PluginValidationError(f"Invalid JSON in {field_name}: {exc}") from exc
    if not isinstance(parsed, dict):
        raise PluginValidationError(f"{field_name} must contain a JSON object")
    return parsed


def _parse_marketplace_plugin_entry(
    raw_entry: object,
    *,
    index: int,
    plugin_root: str | None,
) -> MarketplacePluginEntry:
    if not isinstance(raw_entry, Mapping):
        raise PluginValidationError(f"plugins[{index}] must be an object")
    name = validate_plugin_identifier(raw_entry.get("name"), kind="plugin")
    source = _parse_plugin_source(
        raw_entry.get("source"),
        field_name=f"plugins[{index}].source",
        plugin_root=plugin_root,
    )
    strict_raw = raw_entry.get("strict", True)
    if not isinstance(strict_raw, bool):
        raise PluginValidationError(f"plugins[{index}].strict must be a boolean")

    components = _parse_component_fields(raw_entry, scope=f"plugins[{index}]")
    return MarketplacePluginEntry(
        name=name,
        source=source,
        description=_optional_str(raw_entry.get("description")) or "",
        version=_optional_str(raw_entry.get("version")),
        author=_parse_person_field(raw_entry.get("author"), field_name="author"),
        homepage=_optional_str(raw_entry.get("homepage")),
        repository=_optional_str(raw_entry.get("repository")),
        license=_optional_str(raw_entry.get("license")),
        keywords=_parse_string_tuple(raw_entry.get("keywords"), field_name="keywords"),
        category=_optional_str(raw_entry.get("category")),
        strict=strict_raw,
        skills=components.skills,
        commands=components.commands,
        agents=components.agents,
        hooks_paths=components.hooks_paths,
        has_inline_hooks=components.has_inline_hooks,
        mcp_servers_files=components.mcp_servers_files,
        inline_mcp_servers=components.inline_mcp_servers,
        lsp_servers_files=components.lsp_servers_files,
        has_inline_lsp_servers=components.has_inline_lsp_servers,
    )


def _parse_plugin_source(
    raw_source: object,
    *,
    field_name: str,
    plugin_root: str | None,
) -> PluginSourceSpec:
    if isinstance(raw_source, str):
        rel = validate_relative_subpath(raw_source, field_name=field_name, allow_dot=True)
        if plugin_root and plugin_root != ".":
            joined = plugin_root if rel == "." else f"{plugin_root}/{rel}"
        else:
            joined = rel
        return PluginSourceSpec(kind="relative", path=joined)

    if not isinstance(raw_source, Mapping):
        raise PluginValidationError(f"{field_name} must be a relative path or source object")

    kind = raw_source.get("source")
    ref = (
        validate_git_ref(raw_source["ref"], field_name=f"{field_name}.ref")
        if raw_source.get("ref") is not None
        else None
    )
    sha = (
        validate_git_sha(raw_source["sha"], field_name=f"{field_name}.sha")
        if raw_source.get("sha") is not None
        else None
    )
    raw_subdir = raw_source.get("path") if "path" in raw_source else raw_source.get("subdir")
    subdir = (
        validate_relative_subpath(raw_subdir, field_name=f"{field_name}.path", allow_dot=False)
        if raw_subdir is not None
        else None
    )

    if kind == "github":
        repo = validate_github_repo(raw_source.get("repo"), field_name=f"{field_name}.repo")
        return PluginSourceSpec(
            kind="github",
            repo=repo,
            url=f"https://github.com/{repo}.git",
            ref=ref,
            sha=sha,
            subdir=subdir,
        )
    if kind in {"url", "git"}:
        url = validate_git_url(raw_source.get("url"), field_name=f"{field_name}.url")
        return PluginSourceSpec(kind="git", url=url, ref=ref, sha=sha, subdir=subdir)
    if kind == "git-subdir":
        if subdir is None:
            raise PluginValidationError(f"{field_name}.path is required for git-subdir sources")
        if raw_source.get("url") is not None:
            raw_url = raw_source["url"]
            if isinstance(raw_url, str) and "://" not in raw_url and ":" not in raw_url:
                subdir_repo = validate_github_repo(raw_url, field_name=f"{field_name}.url")
                url = f"https://github.com/{subdir_repo}.git"
            else:
                url = validate_git_url(raw_url, field_name=f"{field_name}.url")
                subdir_repo = None
        elif raw_source.get("repo") is not None:
            subdir_repo = validate_github_repo(raw_source["repo"], field_name=f"{field_name}.repo")
            url = f"https://github.com/{subdir_repo}.git"
        else:
            raise PluginValidationError(
                f"{field_name} requires 'url' or 'repo' for git-subdir sources"
            )
        return PluginSourceSpec(
            kind="git-subdir",
            url=url,
            repo=subdir_repo,
            ref=ref,
            sha=sha,
            subdir=subdir,
        )
    raise PluginValidationError(f"Unsupported plugin source kind in {field_name}: {kind!r}")


class _ParsedComponents:
    def __init__(
        self,
        *,
        skills: tuple[str, ...],
        commands: tuple[str, ...],
        agents: tuple[str, ...],
        hooks_paths: tuple[str, ...],
        has_inline_hooks: bool,
        mcp_servers_files: tuple[str, ...],
        inline_mcp_servers: dict[str, dict[str, Any]],
        lsp_servers_files: tuple[str, ...],
        has_inline_lsp_servers: bool,
    ) -> None:
        self.skills = skills
        self.commands = commands
        self.agents = agents
        self.hooks_paths = hooks_paths
        self.has_inline_hooks = has_inline_hooks
        self.mcp_servers_files = mcp_servers_files
        self.inline_mcp_servers = inline_mcp_servers
        self.lsp_servers_files = lsp_servers_files
        self.has_inline_lsp_servers = has_inline_lsp_servers


def _parse_component_fields(data: Mapping[str, Any], *, scope: str) -> _ParsedComponents:
    skills = _parse_subpath_list(data.get("skills"), field_name=f"{scope}.skills")
    commands = _parse_subpath_list(data.get("commands"), field_name=f"{scope}.commands")
    agents = _parse_subpath_list(data.get("agents"), field_name=f"{scope}.agents")

    hooks_raw = data.get("hooks")
    hooks_paths: tuple[str, ...] = ()
    has_inline_hooks = False
    if isinstance(hooks_raw, Mapping):
        has_inline_hooks = bool(hooks_raw)
    elif hooks_raw is not None:
        hooks_paths = _parse_subpath_list(hooks_raw, field_name=f"{scope}.hooks")

    mcp_raw = data.get("mcpServers")
    mcp_files: tuple[str, ...] = ()
    inline_mcp: dict[str, dict[str, Any]] = {}
    if isinstance(mcp_raw, Mapping):
        for server_name, server_cfg in mcp_raw.items():
            if not isinstance(server_name, str) or not isinstance(server_cfg, Mapping):
                raise PluginValidationError(
                    f"{scope}.mcpServers inline entries must map server names to objects"
                )
            inline_mcp[server_name] = dict(server_cfg)
    elif mcp_raw is not None:
        mcp_files = _parse_subpath_list(mcp_raw, field_name=f"{scope}.mcpServers")

    lsp_raw = data.get("lspServers")
    lsp_files: tuple[str, ...] = ()
    has_inline_lsp = False
    if isinstance(lsp_raw, Mapping):
        has_inline_lsp = bool(lsp_raw)
    elif lsp_raw is not None:
        lsp_files = _parse_subpath_list(lsp_raw, field_name=f"{scope}.lspServers")

    return _ParsedComponents(
        skills=skills,
        commands=commands,
        agents=agents,
        hooks_paths=hooks_paths,
        has_inline_hooks=has_inline_hooks,
        mcp_servers_files=mcp_files,
        inline_mcp_servers=inline_mcp,
        lsp_servers_files=lsp_files,
        has_inline_lsp_servers=has_inline_lsp,
    )


def _parse_subpath_list(raw: object, *, field_name: str) -> tuple[str, ...]:
    if raw is None:
        return ()
    if isinstance(raw, str):
        return (validate_relative_subpath(raw, field_name=field_name, allow_dot=True),)
    if isinstance(raw, list):
        return tuple(
            validate_relative_subpath(item, field_name=f"{field_name}[{idx}]", allow_dot=True)
            for idx, item in enumerate(raw)
        )
    raise PluginValidationError(f"{field_name} must be a path string or list of path strings")


def _parse_person_field(raw: object, *, field_name: str) -> str | None:
    if raw is None:
        return None
    if isinstance(raw, str):
        stripped = raw.strip()
        return stripped or None
    if isinstance(raw, Mapping):
        name = _optional_str(raw.get("name"))
        email = _optional_str(raw.get("email"))
        if name and email:
            return f"{name} <{email}>"
        return name or email
    raise PluginValidationError(f"{field_name} must be a string or object")


def _parse_string_tuple(raw: object, *, field_name: str) -> tuple[str, ...]:
    if raw is None:
        return ()
    if not isinstance(raw, list) or not all(isinstance(item, str) for item in raw):
        raise PluginValidationError(f"{field_name} must be a list of strings")
    return tuple(item for item in raw if item.strip())


def _optional_str(raw: object) -> str | None:
    if isinstance(raw, str):
        stripped = raw.strip()
        return stripped or None
    return None


def _merge_paths(first: tuple[str, ...], second: tuple[str, ...]) -> tuple[str, ...]:
    seen: set[str] = set()
    ordered: list[str] = []
    for item in (*first, *second):
        if item not in seen:
            seen.add(item)
            ordered.append(item)
    return tuple(ordered)


def _discover_skills(
    plugin_root: Path,
    declared: tuple[str, ...],
    diagnostics: list[PluginDiagnostic],
) -> tuple[str, ...]:
    root_resolved = plugin_root.resolve(strict=True)
    discovered: set[str] = set()
    candidates: list[tuple[str, bool]] = [("skills", False), *((path, True) for path in declared)]
    for rel, explicit in candidates:
        target = resolve_contained_path(plugin_root, rel, field_name="skills")
        if not target.exists():
            if explicit:
                diagnostics.append(
                    PluginDiagnostic(
                        code="missing-component-path",
                        severity="warning",
                        message=f"Declared skills path does not exist: {rel}",
                        path=rel,
                    )
                )
            continue
        if not target.is_dir():
            if explicit:
                diagnostics.append(
                    PluginDiagnostic(
                        code="missing-component-path",
                        severity="warning",
                        message=f"Declared skills path is not a directory: {rel}",
                        path=rel,
                    )
                )
            continue

        direct_skill = target / "SKILL.md"
        if is_link_like(direct_skill):
            raise PluginSecurityError(f"Skill file must not be a symlink: {direct_skill}")
        if direct_skill.is_file():
            discovered.add(target.relative_to(root_resolved).as_posix())

        with os.scandir(target) as entries:
            for entry in entries:
                entry_path = Path(entry.path)
                if is_link_like(entry_path):
                    raise PluginSecurityError(f"Skill entry must not be a symlink: {entry_path}")
                if entry.is_dir(follow_symlinks=False):
                    nested_skill = entry_path / "SKILL.md"
                    if is_link_like(nested_skill):
                        raise PluginSecurityError(
                            f"Skill file must not be a symlink: {nested_skill}"
                        )
                    if nested_skill.is_file():
                        discovered.add(entry_path.relative_to(root_resolved).as_posix())

    return tuple(sorted(discovered))


def _discover_markdown_files(
    plugin_root: Path,
    *,
    default_dir: str,
    declared: tuple[str, ...],
    field_name: str,
) -> tuple[tuple[str, ...], tuple[str, ...]]:
    root_resolved = plugin_root.resolve(strict=True)
    discovered: set[str] = set()
    missing_explicit: list[str] = []

    def _walk_dir(directory: Path, depth: int) -> None:
        if depth > MAX_PLUGIN_DEPTH:
            raise PluginSecurityError(
                f"{field_name} directory depth exceeds limit ({MAX_PLUGIN_DEPTH}): {directory}"
            )
        with os.scandir(directory) as entries:
            for entry in entries:
                entry_path = Path(entry.path)
                if is_link_like(entry_path):
                    raise PluginSecurityError(
                        f"{field_name} entry must not be a symlink: {entry_path}"
                    )
                if entry.is_dir(follow_symlinks=False):
                    _walk_dir(entry_path, depth + 1)
                elif entry.is_file(follow_symlinks=False) and entry_path.suffix == ".md":
                    discovered.add(entry_path.relative_to(root_resolved).as_posix())

    candidates: list[tuple[str, bool]] = [
        (default_dir, False),
        *((path, True) for path in declared),
    ]
    for rel, explicit in candidates:
        target = resolve_contained_path(plugin_root, rel, field_name=field_name)
        if not target.exists():
            if explicit:
                missing_explicit.append(rel)
            continue
        if target.is_file():
            if target.suffix == ".md":
                discovered.add(target.relative_to(root_resolved).as_posix())
            continue
        if target.is_dir():
            depth = 0 if rel == "." else len(rel.split("/"))
            _walk_dir(target, depth)

    return tuple(sorted(discovered)), tuple(missing_explicit)


def _discover_commands(
    plugin_root: Path,
    declared: tuple[str, ...],
    diagnostics: list[PluginDiagnostic],
) -> tuple[str, ...]:
    discovered, missing = _discover_markdown_files(
        plugin_root,
        default_dir="commands",
        declared=declared,
        field_name="commands",
    )
    for rel in missing:
        diagnostics.append(
            PluginDiagnostic(
                code="missing-component-path",
                severity="warning",
                message=f"Declared commands path does not exist: {rel}",
                path=rel,
            )
        )
    return discovered


def _discover_mcp_servers(
    plugin_root: Path,
    declared_files: tuple[str, ...],
    inline_mcp: dict[str, dict[str, Any]],
    diagnostics: list[PluginDiagnostic],
) -> tuple[tuple[str, ...], tuple[str, ...]]:
    root_resolved = plugin_root.resolve(strict=True)
    config_files: list[str] = []
    server_names: set[str] = set(inline_mcp.keys())
    candidates: list[tuple[str, bool]] = [
        (".mcp.json", False),
        *((path, True) for path in declared_files),
    ]
    seen_files: set[str] = set()
    for rel, explicit in candidates:
        target = resolve_contained_path(plugin_root, rel, field_name="mcpServers")
        if not target.exists():
            if explicit:
                diagnostics.append(
                    PluginDiagnostic(
                        code="missing-component-path",
                        severity="warning",
                        message=f"Declared MCP config path does not exist: {rel}",
                        path=rel,
                    )
                )
            continue
        rel_posix = target.relative_to(root_resolved).as_posix()
        if rel_posix in seen_files:
            continue
        seen_files.add(rel_posix)
        config_files.append(rel_posix)
        try:
            payload = _read_bounded_json(target, field_name=rel_posix)
        except PluginValidationError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-mcp-config",
                    severity="error",
                    message=str(exc),
                    path=rel_posix,
                )
            )
            continue

        raw_servers = payload.get("mcpServers") if "mcpServers" in payload else payload
        if not isinstance(raw_servers, Mapping):
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-mcp-config",
                    severity="error",
                    message=f"MCP config {rel_posix} must map server names to objects",
                    path=rel_posix,
                )
            )
            continue
        for server_name, server_cfg in raw_servers.items():
            if isinstance(server_name, str) and isinstance(server_cfg, Mapping):
                server_names.add(server_name)
            else:
                diagnostics.append(
                    PluginDiagnostic(
                        code="invalid-mcp-config",
                        severity="error",
                        message=f"Invalid MCP server entry {server_name!r} in {rel_posix}",
                        path=rel_posix,
                    )
                )

    sorted_names = tuple(sorted(server_names))
    if sorted_names:
        diagnostics.append(
            PluginDiagnostic(
                code="mcp-confirmation-required",
                severity="info",
                message=(
                    f"Plugin bundles {len(sorted_names)} MCP server(s) "
                    f"({', '.join(sorted_names)}) requiring explicit launch confirmation"
                ),
            )
        )
    return tuple(sorted(config_files)), sorted_names


def _discover_unsupported_hooks(
    plugin_root: Path,
    declared_hooks: tuple[str, ...],
    has_inline_hooks: bool,
    diagnostics: list[PluginDiagnostic],
) -> tuple[str, ...]:
    root_resolved = plugin_root.resolve(strict=True)
    found: set[str] = set()
    for rel, explicit in [("hooks/hooks.json", False), *((p, True) for p in declared_hooks)]:
        target = resolve_contained_path(plugin_root, rel, field_name="hooks")
        if target.exists():
            found.add(target.relative_to(root_resolved).as_posix())
        elif explicit:
            found.add(rel)
    if has_inline_hooks:
        found.add("inline:hooks")
    ordered = tuple(sorted(found))
    if ordered:
        diagnostics.append(
            PluginDiagnostic(
                code="unsupported-hooks",
                severity="warning",
                message=(
                    "Plugin declares Claude Code hooks, which Wisp does not execute: "
                    + ", ".join(ordered)
                ),
                path=ordered[0] if ordered[0] != "inline:hooks" else None,
            )
        )
    return ordered


def _discover_unsupported_agents(
    plugin_root: Path,
    declared_agents: tuple[str, ...],
    diagnostics: list[PluginDiagnostic],
) -> tuple[str, ...]:
    discovered, missing = _discover_markdown_files(
        plugin_root,
        default_dir="agents",
        declared=declared_agents,
        field_name="agents",
    )
    ordered = tuple(sorted({*discovered, *missing}))
    if ordered:
        diagnostics.append(
            PluginDiagnostic(
                code="unsupported-agents",
                severity="warning",
                message=(
                    "Plugin bundles custom agent personas, which Wisp does not load: "
                    + ", ".join(ordered)
                ),
                path=ordered[0],
            )
        )
    return ordered


def _discover_unsupported_lsp(
    plugin_root: Path,
    declared_lsp_files: tuple[str, ...],
    has_inline_lsp: bool,
    diagnostics: list[PluginDiagnostic],
) -> tuple[str, ...]:
    root_resolved = plugin_root.resolve(strict=True)
    found: set[str] = set()
    for rel, explicit in [(".lsp.json", False), *((path, True) for path in declared_lsp_files)]:
        target = resolve_contained_path(plugin_root, rel, field_name="lspServers")
        if target.exists():
            found.add(target.relative_to(root_resolved).as_posix())
        elif explicit:
            found.add(rel)
    if has_inline_lsp:
        found.add("inline:lspServers")
    ordered = tuple(sorted(found))
    if ordered:
        first_file = next((item for item in ordered if item != "inline:lspServers"), None)
        diagnostics.append(
            PluginDiagnostic(
                code="unsupported-lsp",
                severity="warning",
                message="Plugin declares LSP server configuration, which Wisp does not load",
                path=first_file,
            )
        )
    return ordered
