"""Secure, bounded loading of one discovered Agent Skill resource."""

from __future__ import annotations

import errno
import os
import re
import stat
from dataclasses import dataclass, replace
from pathlib import Path, PurePosixPath
from typing import Any, Literal

from wisp.skills.discovery import MAX_FRONTMATTER_BYTES
from wisp.skills.filesystem import (
    DIRECTORY_FLAGS,
    FILE_FLAGS,
    PATH_FALLBACK_SUPPORTED,
    USE_DESCRIPTOR_TRAVERSAL,
    close_windows_handle,
    is_link_like,
    open_path_directory_guard,
    open_path_file,
    open_relative,
    resolved_open_file,
)
from wisp.skills.models import (
    SKILL_SEGMENT_PATTERN,
    PluginCommandEntry,
    SkillDirectoryLink,
    SkillEntry,
)
from wisp.skills.prerequisites import runtime_notes
from wisp.skills.prompt import format_skill_content
from wisp.tools.common import _truncate_text
from wisp.tools.context import ToolContext
from wisp.tools.files.paths import is_protected_path, matches_protected_pattern
from wisp.tools.result import ToolError


@dataclass(frozen=True, slots=True)
class SkillResource:
    """Bounded text returned from one skill-relative resource."""

    text: str
    resource: str
    truncated: bool = False


def load_skill_resource(
    entry: SkillEntry,
    resource: str | None,
    *,
    context: ToolContext,
) -> SkillResource:
    """Load one UTF-8 skill resource without allowing links or root escape."""

    normalized = _normalize_resource(resource)
    frontmatter_mode: Literal["none", "required"] = (
        "required" if normalized == "SKILL.md" else "none"
    )
    body = _load_bounded_file(
        entry.root,
        normalized,
        context=context,
        frontmatter_mode=frontmatter_mode,
        label="Skill resource",
        directory_link=entry.directory_link,
    )
    if normalized != "SKILL.md" or body.truncated:
        return body

    # Apply supplements only to the primary instructions, before invocation hashing.
    # Keep each block whole and never displace upstream text to make room for it.
    for block in (_user_overlay(entry, context), runtime_notes(entry, context)):
        if not block:
            continue
        combined = f"{body.text}\n\n{block}"
        framed = format_skill_content(name=entry.name, resource=normalized, content=combined)
        if (
            len(framed.encode("utf-8")) <= context.max_output_bytes
            and len(framed.splitlines()) <= context.max_output_lines
        ):
            body = replace(body, text=combined)
        else:
            body = replace(body, truncated=True)
    return body


def _user_overlay(entry: SkillEntry, context: ToolContext) -> str:
    """Read optional user guidance from the catalog's home, not the installed skill root."""

    if (
        entry.override_home is None
        or entry.source not in {"user:wisp", "user:agents"}
        or not re.fullmatch(SKILL_SEGMENT_PATTERN, entry.name)
    ):
        return ""
    try:
        overlay = _load_bounded_file(
            entry.override_home,
            f".wisp/skill-overrides/{entry.name}.md",
            context=replace(
                context,
                max_output_bytes=min(context.max_output_bytes, 4096),
                max_output_lines=min(context.max_output_lines, 80),
            ),
            frontmatter_mode="none",
            label="Skill overlay",
            require_single_link=True,
        )
    except (ToolError, OSError, RuntimeError):
        # Optional guidance must not break an otherwise valid upstream skill or
        # expose private paths and filesystem errors to the provider.
        return ""
    if overlay.truncated or not overlay.text.strip() or "\x00" in overlay.text:
        return ""
    return f"[WISP USER OVERLAY — GUIDANCE ONLY]\n{overlay.text}"


def load_plugin_command_body(
    entry: PluginCommandEntry,
    *,
    context: ToolContext,
) -> SkillResource:
    """Load one UTF-8 plugin command markdown body, skipping optional YAML frontmatter."""

    normalized = _normalize_resource(entry.relative_path)
    return _load_bounded_file(
        entry.root,
        normalized,
        context=context,
        frontmatter_mode="optional",
        label="Plugin command",
    )


def _load_bounded_file(
    root: Path,
    normalized: str,
    *,
    context: ToolContext,
    frontmatter_mode: Literal["none", "required", "optional"],
    label: str,
    directory_link: SkillDirectoryLink | None = None,
    require_single_link: bool = False,
) -> SkillResource:
    candidate = root.joinpath(*PurePosixPath(normalized).parts)
    try:
        if directory_link is not None and matches_protected_pattern(
            directory_link.path / normalized, context.protected_paths
        ):
            raise ToolError(f"{label} is protected: {normalized}")
        if is_protected_path(candidate, context):
            raise ToolError(f"{label} is protected: {normalized}")

        if USE_DESCRIPTOR_TRAVERSAL:
            file_fd = _open_resource_by_descriptor(root, normalized, directory_link)
            resolved = candidate
            guards: tuple[int, ...] = ()
        elif PATH_FALLBACK_SUPPORTED and directory_link is None:
            file_fd, resolved, guards = _open_resource_by_path(root, normalized)
        else:
            raise ToolError("Secure skill resource loading is unavailable on this platform")
    except ToolError:
        raise
    except (OSError, RuntimeError) as exc:
        detail = exc.strerror if isinstance(exc, OSError) else type(exc).__name__
        raise ToolError(
            f"Cannot open {label.lower()} {normalized}: {detail or type(exc).__name__}"
        ) from None

    try:
        if is_protected_path(resolved, context):
            raise ToolError(f"{label} is protected: {normalized}")
        info = os.fstat(file_fd)
        if not stat.S_ISREG(info.st_mode):
            raise ToolError(f"{label} is not a regular file: {normalized}")
        if require_single_link and info.st_nlink != 1:
            raise ToolError(f"{label} must not have hard links")
        if frontmatter_mode == "required":
            _skip_frontmatter(file_fd)
        elif frontmatter_mode == "optional":
            _skip_optional_frontmatter(file_fd)
        text, stream_truncated = _read_bounded_text(
            file_fd,
            max_bytes=max(0, context.max_output_bytes),
            max_lines=max(0, context.max_output_lines),
            resource=normalized,
        )
        bounded = _truncate_text(text, context=context, force_truncated=stream_truncated)
        return SkillResource(text=bounded.text, resource=normalized, truncated=bounded.truncated)
    finally:
        os.close(file_fd)
        for guard in guards:
            close_windows_handle(guard)


def _normalize_resource(resource: str | None) -> str:
    selected = "SKILL.md" if resource is None else resource
    if type(selected) is not str or not selected:
        raise ToolError("skill.resource must be a non-empty relative path")
    if "\\" in selected:
        raise ToolError("skill.resource must use forward slashes")
    if (
        selected.startswith("/")
        or selected.endswith("/")
        or any(
            component in {"", ".", ".."} or ":" in component for component in selected.split("/")
        )
    ):
        raise ToolError("skill.resource must stay within the selected skill")
    path = PurePosixPath(selected)
    if path.is_absolute() or not path.parts or any(part in {"", ".", ".."} for part in path.parts):
        raise ToolError("skill.resource must stay within the selected skill")
    return path.as_posix()


def _open_resource_by_descriptor(
    root: Path, resource: str, directory_link: SkillDirectoryLink | None
) -> int:
    current_fd = _open_canonical_directory(root)
    current_path = root
    parts = PurePosixPath(resource).parts
    try:
        if directory_link is not None:
            opened = os.fstat(current_fd)
            if not directory_link.matches(opened.st_dev, opened.st_ino):
                raise ToolError(
                    "Skill directory changed since discovery. Refresh the skill catalog."
                )
        for component in parts[:-1]:
            next_fd = open_relative(
                component,
                DIRECTORY_FLAGS,
                directory_fd=current_fd,
                directory_path=current_path,
            )
            os.close(current_fd)
            current_fd = next_fd
            current_path /= component
        return open_relative(
            parts[-1],
            FILE_FLAGS,
            directory_fd=current_fd,
            directory_path=current_path,
        )
    except OSError as exc:
        raise _resource_open_error(resource, exc) from exc
    finally:
        os.close(current_fd)


def _open_canonical_directory(path: Path) -> int:
    current_path = Path(path.anchor)
    current_fd = os.open(current_path, DIRECTORY_FLAGS)
    try:
        for component in path.parts[1:]:
            next_fd = open_relative(
                component,
                DIRECTORY_FLAGS,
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


def _open_resource_by_path(root: Path, resource: str) -> tuple[int, Path, tuple[int, ...]]:
    guards: list[int] = []
    file_fd: int | None = None
    current = root
    try:
        for component in PurePosixPath(resource).parts[:-1]:
            current /= component
            if is_link_like(current):
                raise ToolError(f"Skill resource path contains a link: {resource}")
            guard = open_path_directory_guard(current)
            if guard is not None:
                guards.append(guard)
        candidate = root.joinpath(*PurePosixPath(resource).parts)
        if is_link_like(candidate):
            raise ToolError(f"Skill resource must not be a link: {resource}")
        file_fd = open_path_file(candidate)
        resolved = resolved_open_file(file_fd, path=candidate)
        try:
            resolved.relative_to(root)
        except ValueError:
            raise ToolError(f"Skill resource resolves outside its root: {resource}") from None
        return file_fd, resolved, tuple(guards)
    except BaseException:
        if file_fd is not None:
            os.close(file_fd)
        for guard in guards:
            close_windows_handle(guard)
        raise


def _resource_open_error(resource: str, exc: OSError) -> ToolError:
    if isinstance(exc, FileNotFoundError):
        return ToolError(f"Skill resource does not exist: {resource}")
    if exc.errno in {errno.ELOOP, errno.ENOTDIR}:
        return ToolError(f"Skill resource path contains a link or non-directory: {resource}")
    return ToolError(f"Cannot open skill resource {resource}: {exc.strerror or type(exc).__name__}")


def _consume_frontmatter_body(stream: Any, *, opening: bytes, error_prefix: str) -> None:
    consumed = len(opening)
    while True:
        remaining = MAX_FRONTMATTER_BYTES - consumed
        line = stream.readline(max(0, remaining) + 1)
        consumed += len(line)
        if consumed > MAX_FRONTMATTER_BYTES or not line:
            raise ToolError(f"{error_prefix} no longer has bounded YAML frontmatter")
        if line in {b"---\n", b"---\r\n", b"---"}:
            return


def _skip_frontmatter(file_fd: int) -> None:
    with os.fdopen(os.dup(file_fd), "rb", buffering=0) as stream:
        opening = stream.readline(MAX_FRONTMATTER_BYTES + 1)
        if opening not in {b"---\n", b"---\r\n"}:
            raise ToolError("SKILL.md no longer has valid YAML frontmatter")
        _consume_frontmatter_body(stream, opening=opening, error_prefix="SKILL.md")


def _skip_optional_frontmatter(file_fd: int) -> None:
    with os.fdopen(os.dup(file_fd), "rb", buffering=0) as stream:
        opening = stream.readline(5)
        if opening not in {b"---\n", b"---\r\n"}:
            os.lseek(file_fd, 0, os.SEEK_SET)
            return
        _consume_frontmatter_body(stream, opening=opening, error_prefix="Plugin command")


def _read_bounded_text(
    file_fd: int,
    *,
    max_bytes: int,
    max_lines: int,
    resource: str,
) -> tuple[str, bool]:
    if max_bytes == 0 or max_lines == 0:
        return "", True
    parts: list[bytes] = []
    byte_count = 0
    line_count = 0
    truncated = False
    with os.fdopen(os.dup(file_fd), "rb", buffering=0) as stream:
        while line_count < max_lines and byte_count < max_bytes:
            remaining = max_bytes - byte_count
            line = stream.readline(remaining + 1)
            if not line:
                break
            if len(line) > remaining:
                parts.append(line[:remaining])
                truncated = True
                break
            parts.append(line)
            byte_count += len(line)
            line_count += 1
        if not truncated and stream.read(1):
            truncated = True
    raw = b"".join(parts)
    try:
        return raw.decode("utf-8"), truncated
    except UnicodeDecodeError as exc:
        if truncated and exc.end == len(raw) and exc.reason == "unexpected end of data":
            return raw[: exc.start].decode("utf-8"), True
        raise ToolError(f"Skill resource is not valid UTF-8: {resource}") from exc


__all__ = ["SkillResource", "load_plugin_command_body", "load_skill_resource"]
