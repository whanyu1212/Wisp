"""Immutable values produced by Agent Skills discovery."""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator
from typing_extensions import TypeAliasType

SKILL_SEGMENT_PATTERN = r"[a-z0-9]+(?:-[a-z0-9]+)*"
SKILL_NAME_PATTERN = rf"^{SKILL_SEGMENT_PATTERN}(?::{SKILL_SEGMENT_PATTERN})?$"
MAX_SKILL_SEGMENT_LENGTH = 64
_PLUGIN_COMMAND_NAME_RE = re.compile(rf"^({SKILL_SEGMENT_PATTERN}):({SKILL_SEGMENT_PATTERN})$")

SkillSource = TypeAliasType(
    "SkillSource",
    Literal[
        "project:wisp",
        "project:agents",
        "project:plugin",
        "user:wisp",
        "user:agents",
        "user:plugin",
        "package:wisp",
    ],
)
SkillDiagnosticSeverity = TypeAliasType("SkillDiagnosticSeverity", Literal["warning", "error"])
SkillDiagnosticCode = TypeAliasType(
    "SkillDiagnosticCode",
    Literal[
        "catalog-limit",
        "entry-symlink",
        "file-unreadable",
        "invalid-frontmatter",
        "invalid-metadata",
        "invalid-yaml",
        "path-escape",
        "protected-path",
        "root-entry-limit",
        "root-metadata-limit",
        "root-not-directory",
        "root-symlink",
        "root-unreadable",
        "shadowed",
        "unsupported-field",
    ],
)


class SkillInvocationEvidence(BaseModel):
    """Typed evidence retained with one explicitly expanded user message."""

    model_config = ConfigDict(frozen=True, extra="forbid", strict=True)

    name: str = Field(pattern=SKILL_NAME_PATTERN, max_length=129)
    original_content: str
    request: str
    content_sha256: str = Field(pattern=r"^[0-9a-f]{64}$")
    instructions_truncated: bool = False

    @field_validator("name")
    @classmethod
    def _validate_segment_lengths(cls, value: str) -> str:
        for segment in value.split(":"):
            if len(segment) > MAX_SKILL_SEGMENT_LENGTH:
                raise ValueError(
                    f"skill name segment exceeds {MAX_SKILL_SEGMENT_LENGTH} characters"
                )
        return value


@dataclass(frozen=True, slots=True)
class SkillDirectoryLink:
    """Original user entry for path policy and identity of its opened directory."""

    path: Path
    device: int
    inode: int

    def matches(self, device: int, inode: int) -> bool:
        return (device, inode) == (self.device, self.inode)


class SkillPrerequisites(BaseModel):
    """Advisory PATH results, never permissions or a guarantee a skill works."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    found: tuple[str, ...] = ()
    missing: tuple[str, ...] = ()
    hints_found: tuple[str, ...] = ()
    hints_missing: tuple[str, ...] = ()
    invalid: bool = False


@dataclass(frozen=True, slots=True)
class SkillEntry:
    """Validated metadata and the internal root for one discoverable skill."""

    name: str
    description: str
    source: SkillSource
    root: Path
    license: str | None = None
    compatibility: str | None = None
    metadata: tuple[tuple[str, str], ...] = ()
    allowed_tools: str | None = None
    plugin_root: Path | None = None
    plugin_data: Path | None = None
    directory_link: SkillDirectoryLink | None = None
    prerequisites: SkillPrerequisites | None = None
    # Set only for user installations. Never infer this from an installer symlink target.
    override_home: Path | None = None


@dataclass(frozen=True, slots=True)
class PluginCommandEntry:
    """Validated metadata and location for one plugin prompt command."""

    name: str
    description: str
    root: Path
    relative_path: str
    source: SkillSource = "user:plugin"
    argument_hint: str | None = None
    plugin_root: Path | None = None
    plugin_data: Path | None = None

    def __post_init__(self) -> None:
        match = _PLUGIN_COMMAND_NAME_RE.fullmatch(self.name)
        if match is None:
            raise ValueError(f"invalid plugin command name: {self.name!r}")
        plugin_part, command_part = match.group(1), match.group(2)
        if plugin_part == "skill":
            raise ValueError("plugin command prefix 'skill' is reserved")
        if (
            len(plugin_part) > MAX_SKILL_SEGMENT_LENGTH
            or len(command_part) > MAX_SKILL_SEGMENT_LENGTH
        ):
            raise ValueError(
                f"plugin command name segment exceeds {MAX_SKILL_SEGMENT_LENGTH} characters"
            )
        if (
            not self.relative_path
            or "\\" in self.relative_path
            or self.relative_path.startswith("/")
            or self.relative_path.endswith("/")
        ):
            raise ValueError(f"invalid plugin command relative_path: {self.relative_path!r}")
        parts = PurePosixPath(self.relative_path).parts
        if (
            PurePosixPath(self.relative_path).is_absolute()
            or not parts
            or any(part in {"", ".", ".."} or ":" in part for part in parts)
        ):
            raise ValueError(f"invalid plugin command relative_path: {self.relative_path!r}")

    @property
    def path(self) -> Path:
        """Return the host path to the markdown command file under ``root``."""

        return self.root.joinpath(*PurePosixPath(self.relative_path).parts)


@dataclass(frozen=True, slots=True)
class SkillDiagnostic:
    """One isolated discovery problem that did not abort the whole catalog."""

    code: SkillDiagnosticCode
    severity: SkillDiagnosticSeverity
    message: str
    source: SkillSource
    path: Path | None = None


@dataclass(frozen=True, slots=True)
class SkillCatalog:
    """A deterministic immutable snapshot of available skill metadata."""

    entries: tuple[SkillEntry, ...] = ()
    diagnostics: tuple[SkillDiagnostic, ...] = ()
    aliases: tuple[tuple[str, str], ...] = ()
    commands: tuple[PluginCommandEntry, ...] = ()

    def get(self, name: str) -> SkillEntry | None:
        """Return one skill by its validated canonical name or unique plugin alias."""

        exact = next((entry for entry in self.entries if entry.name == name), None)
        if exact is not None:
            return exact
        for alias, target in self.aliases:
            if alias == name:
                return next((entry for entry in self.entries if entry.name == target), None)
        return None

    def get_command(self, name: str) -> PluginCommandEntry | None:
        """Return one plugin prompt command by its validated canonical name."""

        return next((command for command in self.commands if command.name == name), None)

    def alias_for(self, canonical_name: str) -> str | None:
        """Return the unambiguous unprefixed alias for ``canonical_name``, if any."""

        for alias, target in self.aliases:
            if target == canonical_name:
                return alias
        return None

    def names(self) -> tuple[str, ...]:
        """Return skill names in deterministic catalog order."""

        return tuple(entry.name for entry in self.entries)

    def command_names(self) -> tuple[str, ...]:
        """Return plugin prompt command names in deterministic catalog order."""

        return tuple(command.name for command in self.commands)
