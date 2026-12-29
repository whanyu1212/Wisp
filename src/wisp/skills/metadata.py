"""Bounded parsing and validation for Agent Skills frontmatter."""

from __future__ import annotations

import os
import re
from collections.abc import Callable
from pathlib import Path
from typing import Any, Literal, cast

import yaml
from typing_extensions import TypeAliasType
from yaml.tokens import AliasToken, AnchorToken, TagToken

from wisp.skills.models import PluginCommandEntry, SkillDiagnostic, SkillEntry, SkillSource

SkillMetadataErrorCode = TypeAliasType(
    "SkillMetadataErrorCode", Literal["invalid-frontmatter", "invalid-metadata", "invalid-yaml"]
)

_SKILL_NAME = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
_SUPPORTED_FIELDS = frozenset(
    {"name", "description", "license", "compatibility", "metadata", "allowed-tools"}
)
_COMMAND_SUPPORTED_FIELDS = frozenset({"description", "argument-hint"})
MAX_ARGUMENT_HINT_CHARS = 256
_MISSING = object()
_YAML_BOOL_TAG = "tag:yaml.org,2002:bool"
_YAML_FLOAT_TAG = "tag:yaml.org,2002:float"
_YAML_INT_TAG = "tag:yaml.org,2002:int"
_YAML_MERGE_TAG = "tag:yaml.org,2002:merge"
_YAML_TIMESTAMP_TAG = "tag:yaml.org,2002:timestamp"
_YAML_12_BOOL = re.compile(r"^(?:true|True|TRUE|false|False|FALSE)$")
_YAML_12_FLOAT = re.compile(
    r"^(?:"
    r"[-+]?(?:(?:[0-9]+\.[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?|[0-9]+[eE][-+]?[0-9]+)"
    r"|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)"
    r")$"
)
_YAML_12_INT = re.compile(
    r"^(?:[-+]?0b[0-1]+|[-+]?0o[0-7]+|[-+]?(?:0|[1-9][0-9]*)|[-+]?0x[0-9a-fA-F]+)$"
)


class SkillMetadataError(ValueError):
    """A bounded, user-actionable failure isolated to one SKILL.md."""

    def __init__(
        self,
        code: SkillMetadataErrorCode,
        message: str,
        *,
        bytes_read: int = 0,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.bytes_read = bytes_read


class _StrictSafeLoader(yaml.SafeLoader):
    """Safe YAML loader that also rejects duplicate mapping keys."""

    def __init__(self, stream: Any) -> None:
        super().__init__(stream)
        self._document_root: yaml.nodes.Node | None = None

    def construct_document(self, node: yaml.nodes.Node) -> object:
        self._document_root = node
        try:
            construct = cast(
                Callable[[yaml.nodes.Node], object],
                super().construct_document,
            )
            return construct(node)
        finally:
            self._document_root = None

    def construct_mapping(
        self,
        node: yaml.nodes.MappingNode,
        deep: bool = False,
    ) -> dict[object, object]:
        mapping: dict[object, object] = {}
        for key_node, value_node in node.value:
            key = self.construct_object(key_node, deep=deep)
            try:
                duplicate = key in mapping
            except TypeError as exc:
                raise yaml.constructor.ConstructorError(
                    "while constructing a mapping",
                    node.start_mark,
                    "mapping keys must be scalar values",
                    key_node.start_mark,
                ) from exc
            if duplicate:
                raise yaml.constructor.ConstructorError(
                    "while constructing a mapping",
                    node.start_mark,
                    f"duplicate key: {key!r}",
                    key_node.start_mark,
                )
            if (
                node is self._document_root
                and key == "name"
                and isinstance(value_node, yaml.nodes.ScalarNode)
            ):
                mapping[key] = self.construct_scalar(value_node)
            else:
                mapping[key] = self.construct_object(value_node, deep=deep)
        return mapping


def _construct_yaml_12_int(loader: _StrictSafeLoader, node: yaml.nodes.ScalarNode) -> int:
    value = loader.construct_scalar(node)
    sign = -1 if value.startswith("-") else 1
    value = value.removeprefix("-").removeprefix("+")
    if value.startswith("0b"):
        return sign * int(value[2:], 2)
    if value.startswith("0o"):
        return sign * int(value[2:], 8)
    if value.startswith("0x"):
        return sign * int(value[2:], 16)
    return sign * int(value, 10)


_StrictSafeLoader.yaml_implicit_resolvers = {
    key: [
        (tag, resolver)
        for tag, resolver in resolvers
        if tag
        not in {
            _YAML_BOOL_TAG,
            _YAML_FLOAT_TAG,
            _YAML_INT_TAG,
            _YAML_MERGE_TAG,
            _YAML_TIMESTAMP_TAG,
        }
    ]
    for key, resolvers in yaml.SafeLoader.yaml_implicit_resolvers.items()
}
for _first_character in "tTfF":
    _StrictSafeLoader.yaml_implicit_resolvers.setdefault(_first_character, []).append(
        (_YAML_BOOL_TAG, _YAML_12_BOOL)
    )
for _first_character in "-+0123456789":
    _StrictSafeLoader.yaml_implicit_resolvers.setdefault(_first_character, []).append(
        (_YAML_INT_TAG, _YAML_12_INT)
    )
for _first_character in "-+0123456789.":
    _StrictSafeLoader.yaml_implicit_resolvers.setdefault(_first_character, []).append(
        (_YAML_FLOAT_TAG, _YAML_12_FLOAT)
    )
_StrictSafeLoader.add_constructor(_YAML_INT_TAG, _construct_yaml_12_int)


def read_skill_metadata(
    metadata_fd: int,
    *,
    source: SkillSource,
    skill_root: Path,
    directory_name: str,
    skill_file: Path,
    max_frontmatter_bytes: int,
    allow_default_name: bool = False,
    name_prefix: str | None = None,
    plugin_root: Path | None = None,
    plugin_data: Path | None = None,
) -> tuple[SkillEntry, int, tuple[SkillDiagnostic, ...]]:
    """Read only frontmatter from an open SKILL.md descriptor and validate it."""

    frontmatter, consumed = _read_frontmatter(
        metadata_fd,
        max_frontmatter_bytes=max_frontmatter_bytes,
    )
    try:
        entry, diagnostics = _parse_entry(
            frontmatter,
            source=source,
            skill_root=skill_root,
            directory_name=directory_name,
            skill_file=skill_file,
            allow_default_name=allow_default_name,
            name_prefix=name_prefix,
            plugin_root=plugin_root,
            plugin_data=plugin_data,
        )
    except SkillMetadataError as exc:
        exc.bytes_read = consumed
        raise
    return entry, consumed, diagnostics


def read_plugin_command_metadata(
    metadata_fd: int,
    *,
    canonical_name: str,
    plugin_root: Path,
    relative_path: str,
    command_file: Path,
    max_frontmatter_bytes: int,
    plugin_data: Path | None = None,
    source: SkillSource = "user:plugin",
) -> tuple[PluginCommandEntry, int, tuple[SkillDiagnostic, ...]]:
    """Read bounded metadata (with optional YAML frontmatter) from a plugin command file."""

    frontmatter: str | None
    with os.fdopen(os.dup(metadata_fd), "rb", buffering=0) as stream:
        opening = stream.readline(5)
        if opening == b"":
            raise SkillMetadataError(
                "invalid-metadata",
                "plugin command file is empty",
                bytes_read=0,
            )
        if opening in {b"---\n", b"---\r\n"}:
            frontmatter, consumed = _read_frontmatter_from_stream(
                stream,
                opening=opening,
                max_frontmatter_bytes=max_frontmatter_bytes,
                subject="plugin command",
            )
        else:
            consumed = _validate_command_probe_utf8(stream, opening)
            frontmatter = None

    if frontmatter is None:
        return (
            PluginCommandEntry(
                name=canonical_name,
                description=f"Run plugin command /{canonical_name}",
                root=plugin_root,
                relative_path=relative_path,
                source=source,
                argument_hint=None,
                plugin_root=plugin_root,
                plugin_data=plugin_data,
            ),
            consumed,
            (),
        )

    try:
        raw = _load_yaml_mapping(frontmatter, allow_empty=True)
        raw_description = _optional_string(raw, "description")
        description = (
            raw_description
            if raw_description is not None
            else f"Run plugin command /{canonical_name}"
        )
        if len(description) > 1024:
            raise SkillMetadataError("invalid-metadata", "description exceeds 1024 characters")
        argument_hint = _optional_string(raw, "argument-hint")
        if argument_hint is not None and len(argument_hint) > MAX_ARGUMENT_HINT_CHARS:
            raise SkillMetadataError(
                "invalid-metadata",
                f"argument-hint exceeds {MAX_ARGUMENT_HINT_CHARS} characters",
            )
    except SkillMetadataError as exc:
        exc.bytes_read = consumed
        raise

    diagnostics = tuple(
        SkillDiagnostic(
            code="unsupported-field",
            severity="warning",
            message=f"unsupported frontmatter field {field!r} was ignored",
            source=source,
            path=command_file,
        )
        for field in sorted(set(raw) - _COMMAND_SUPPORTED_FIELDS)
    )
    return (
        PluginCommandEntry(
            name=canonical_name,
            description=description,
            root=plugin_root,
            relative_path=relative_path,
            source=source,
            argument_hint=argument_hint,
            plugin_root=plugin_root,
            plugin_data=plugin_data,
        ),
        consumed,
        diagnostics,
    )


def _validate_command_probe_utf8(stream: Any, opening: bytes) -> int:
    consumed = len(opening)
    try:
        opening.decode("utf-8")
        return consumed
    except UnicodeDecodeError as first_exc:
        if (
            len(opening) == 5
            and first_exc.reason == "unexpected end of data"
            and first_exc.end == len(opening)
        ):
            tail = stream.read(3)
            consumed += len(tail)
            probe = opening + tail
            try:
                probe.decode("utf-8")
                return consumed
            except UnicodeDecodeError as second_exc:
                if (
                    len(tail) == 3
                    and second_exc.reason == "unexpected end of data"
                    and second_exc.end == len(probe)
                    and second_exc.start > first_exc.start
                ):
                    return consumed
        raise SkillMetadataError(
            "invalid-frontmatter",
            "plugin command file is not valid UTF-8",
            bytes_read=consumed,
        ) from first_exc


def _read_frontmatter(metadata_fd: int, *, max_frontmatter_bytes: int) -> tuple[str, int]:
    with os.fdopen(os.dup(metadata_fd), "rb", buffering=0) as stream:
        opening = stream.readline(max_frontmatter_bytes + 1)
        if opening not in {b"---\n", b"---\r\n"}:
            raise SkillMetadataError(
                "invalid-frontmatter",
                "SKILL.md must start with a YAML frontmatter delimiter",
                bytes_read=len(opening),
            )
        return _read_frontmatter_from_stream(
            stream,
            opening=opening,
            max_frontmatter_bytes=max_frontmatter_bytes,
            subject="SKILL.md",
        )


def _read_frontmatter_from_stream(
    stream: Any,
    *,
    opening: bytes,
    max_frontmatter_bytes: int,
    subject: str,
) -> tuple[str, int]:
    consumed = len(opening)
    if consumed > max_frontmatter_bytes:
        raise SkillMetadataError(
            "invalid-frontmatter",
            f"{subject} frontmatter exceeds {max_frontmatter_bytes} bytes",
            bytes_read=consumed,
        )
    lines: list[bytes] = []
    while True:
        remaining = max_frontmatter_bytes - consumed
        line = stream.readline(max(0, remaining) + 1)
        consumed += len(line)
        if consumed > max_frontmatter_bytes:
            raise SkillMetadataError(
                "invalid-frontmatter",
                f"{subject} frontmatter exceeds {max_frontmatter_bytes} bytes",
                bytes_read=consumed,
            )
        if not line:
            raise SkillMetadataError(
                "invalid-frontmatter",
                f"{subject} has no closing YAML frontmatter delimiter",
                bytes_read=consumed,
            )
        if line in {b"---\n", b"---\r\n", b"---"}:
            break
        lines.append(line)
    try:
        return b"".join(lines).decode("utf-8"), consumed
    except UnicodeDecodeError as exc:
        raise SkillMetadataError(
            "invalid-frontmatter",
            f"{subject} frontmatter is not valid UTF-8",
            bytes_read=consumed,
        ) from exc


def _load_yaml_mapping(frontmatter: str, *, allow_empty: bool = False) -> dict[str, object]:
    try:
        for token in yaml.scan(frontmatter):
            if isinstance(token, (AliasToken, AnchorToken, TagToken)):
                raise SkillMetadataError(
                    "invalid-yaml",
                    "YAML aliases, anchors, and explicit tags are not supported",
                )
        raw: Any = yaml.load(frontmatter, Loader=_StrictSafeLoader)
    except SkillMetadataError:
        raise
    except RecursionError as exc:
        raise SkillMetadataError(
            "invalid-yaml",
            "YAML frontmatter exceeds the supported nesting depth",
        ) from exc
    except ValueError as exc:
        raise SkillMetadataError(
            "invalid-yaml",
            f"invalid YAML scalar value: {exc}",
        ) from exc
    except yaml.YAMLError as exc:
        raise SkillMetadataError("invalid-yaml", f"invalid YAML frontmatter: {exc}") from exc

    if raw is None and allow_empty:
        return {}
    if not isinstance(raw, dict):
        raise SkillMetadataError("invalid-metadata", "frontmatter must be a YAML mapping")
    if not all(type(key) is str for key in raw):
        raise SkillMetadataError("invalid-metadata", "frontmatter keys must be strings")
    return cast(dict[str, object], raw)


def _parse_entry(
    frontmatter: str,
    *,
    source: SkillSource,
    skill_root: Path,
    directory_name: str,
    skill_file: Path,
    allow_default_name: bool = False,
    name_prefix: str | None = None,
    plugin_root: Path | None = None,
    plugin_data: Path | None = None,
) -> tuple[SkillEntry, tuple[SkillDiagnostic, ...]]:
    raw = _load_yaml_mapping(frontmatter, allow_empty=False)

    if allow_default_name:
        raw_name = raw.get("name", _MISSING)
        if raw_name is _MISSING:
            skill_name = directory_name.strip().lower()
        else:
            skill_name = _required_string(raw, "name", strip=False)
        if len(skill_name) > 64 or _SKILL_NAME.fullmatch(skill_name) is None:
            raise SkillMetadataError(
                "invalid-metadata",
                "name must be 1-64 lowercase letters, digits, or single hyphen-separated words",
            )
    else:
        skill_name = _required_string(raw, "name", strip=False)
        if len(skill_name) > 64 or _SKILL_NAME.fullmatch(skill_name) is None:
            raise SkillMetadataError(
                "invalid-metadata",
                "name must be 1-64 lowercase letters, digits, or single hyphen-separated words",
            )
        if skill_name != directory_name:
            raise SkillMetadataError(
                "invalid-metadata",
                f"declared name {skill_name!r} does not match parent directory {directory_name!r}",
            )

    canonical_name = f"{name_prefix}:{skill_name}" if name_prefix is not None else skill_name

    description = _required_string(raw, "description")
    if len(description) > 1024:
        raise SkillMetadataError("invalid-metadata", "description exceeds 1024 characters")

    license_name = _optional_string(raw, "license")
    compatibility = _optional_string(raw, "compatibility")
    if compatibility is not None and len(compatibility) > 500:
        raise SkillMetadataError("invalid-metadata", "compatibility exceeds 500 characters")
    allowed_tools = _allowed_tools(raw)
    metadata_value = raw.get("metadata", _MISSING)
    metadata = () if metadata_value is _MISSING else _metadata_items(metadata_value)

    diagnostics = tuple(
        SkillDiagnostic(
            code="unsupported-field",
            severity="warning",
            message=f"unsupported frontmatter field {field!r} was ignored",
            source=source,
            path=skill_file,
        )
        for field in sorted(set(raw) - _SUPPORTED_FIELDS)
    )
    return (
        SkillEntry(
            name=canonical_name,
            description=description,
            source=source,
            root=skill_root,
            license=license_name,
            compatibility=compatibility,
            metadata=metadata,
            allowed_tools=allowed_tools,
            plugin_root=plugin_root,
            plugin_data=plugin_data,
        ),
        diagnostics,
    )


def _required_string(raw: dict[str, object], field: str, *, strip: bool = True) -> str:
    value = raw.get(field)
    if type(value) is not str or not value.strip():
        raise SkillMetadataError(
            "invalid-metadata",
            f"{field} is required and must be a non-empty string",
        )
    return value.strip() if strip else value


def _optional_string(raw: dict[str, object], field: str) -> str | None:
    value = raw.get(field, _MISSING)
    if value is _MISSING:
        return None
    if type(value) is not str or not value.strip():
        raise SkillMetadataError(
            "invalid-metadata",
            f"{field} must be a non-empty string when provided",
        )
    return value.strip()


def _allowed_tools(raw: dict[str, object]) -> str | None:
    """Accept the string and YAML sequence spellings as descriptive metadata only."""

    tools = raw.get("allowed-tools")
    if not isinstance(tools, list):
        return _optional_string(raw, "allowed-tools")
    if any(type(tool) is not str or not tool.strip() for tool in tools):
        raise SkillMetadataError("invalid-metadata", "allowed-tools must list non-empty strings")
    return " ".join(tool.strip() for tool in tools) or None


def _metadata_items(value: object) -> tuple[tuple[str, str], ...]:
    if not isinstance(value, dict):
        raise SkillMetadataError("invalid-metadata", "metadata must be a string mapping")
    items: list[tuple[str, str]] = []
    for key, item in value.items():
        # Other clients put structured configuration under their own keys.
        # Keep those extensions inert, including any tool or environment requests.
        if type(key) is str and isinstance(item, dict | list):
            continue
        if type(key) is not str or type(item) is not str:
            raise SkillMetadataError("invalid-metadata", "metadata must map strings to strings")
        items.append((key, item))
    return tuple(sorted(items))
