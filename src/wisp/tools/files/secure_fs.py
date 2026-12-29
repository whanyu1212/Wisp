"""Race-resistant filesystem access for built-in tools.

Paths are policy-checked, then opened component-by-component from the filesystem
root. Opening never follows a symlink. A read can opt in to resolving the path it
was given first; the resolved path must pass the same policy checks, and a link
swapped in after resolution makes the open fail rather than escape.
"""

from __future__ import annotations

import errno
import os
import re
import stat
import sys
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

from wisp.tools.context import ToolContext
from wisp.tools.files.paths import is_protected_path
from wisp.tools.result import ToolArgumentError, ToolError

_DIRECTORY_FLAGS = (
    os.O_RDONLY
    | getattr(os, "O_DIRECTORY", 0)
    | getattr(os, "O_NOFOLLOW", 0)
    | getattr(os, "O_CLOEXEC", 0)
)
# macOS has no O_PATH; O_EXEC (0x40000000 in <sys/fcntl.h>) OR'd with O_DIRECTORY
# produces O_SEARCH, opening an ancestor directory for traversal without file-read-data.
_DARWIN_O_EXEC = 0x40000000
_TRAVERSAL_FLAGS = (
    getattr(
        os,
        "O_PATH",
        getattr(os, "O_SEARCH", _DARWIN_O_EXEC) if sys.platform == "darwin" else os.O_RDONLY,
    )
    | getattr(os, "O_DIRECTORY", 0)
    | getattr(os, "O_NOFOLLOW", 0)
    | getattr(os, "O_CLOEXEC", 0)
)
_FILE_FLAGS = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
_SUPPORTED = (
    os.name != "nt"
    and hasattr(os, "O_DIRECTORY")
    and hasattr(os, "O_NOFOLLOW")
    and os.open in os.supports_dir_fd
    and os.mkdir in os.supports_dir_fd
    and os.stat in os.supports_dir_fd
    and os.unlink in os.supports_dir_fd
)


@dataclass(frozen=True, slots=True)
class SecureToolPath:
    """A policy-checked absolute lexical tool path."""

    path: Path
    selected: str
    display: str


@dataclass(slots=True)
class OpenParent:
    """An opened, stable parent directory and an untrusted leaf name."""

    path: SecureToolPath
    fd: int
    leaf: str


def secure_tool_path(
    selected: str | None,
    context: ToolContext,
    *,
    default: str = ".",
    write: bool = False,
    follow_links: bool = False,
) -> SecureToolPath:
    """Validate a tool path against the workspace boundary and protected paths.

    A relative path is taken from the working directory. The path must stay inside
    ``context.boundary()``: the trusted project's root, or the working directory;
    or inside the context's scratch folder.
    The path as written is checked first. On POSIX, when ``follow_links`` or
    ``write`` is set and the path goes through a symbolic link, the resolved path
    must pass the same checks. A read then uses the resolved path; a write is
    refused with a hint that names the link's target, because replacing the file
    would replace the link.

    Args:
        selected (str | None): The path the caller gave, or ``None`` for ``default``.
        context (ToolContext): Working directory, boundary, and path policy.
        default (str): Path used when ``selected`` is ``None``.
        write (bool): Whether the path will be written.
        follow_links (bool): Whether a read may go through symbolic links.

    Returns:
        SecureToolPath: The path to open, with the caller's text for messages.

    Raises:
        ToolArgumentError: When the path contains a NUL character.
        ToolError: When the path or its resolved target is outside the boundary
            or protected, or a write goes through a symbolic link.
    """

    raw = selected if selected is not None else default
    if "\0" in raw:
        raise ToolArgumentError(f"Path contains a NUL character: {raw!r}")
    cwd = context.cwd.resolve(strict=False)
    boundary = context.boundary()
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        candidate = cwd / candidate
    # abspath/normpath are lexical; unlike Path.resolve they do not dereference links.
    absolute = Path(os.path.abspath(os.path.normpath(candidate)))
    if not context.allow_outside_cwd and context.boundary_for(absolute) is None:
        raise ToolError(
            f"Path is outside the workspace: {raw}",
            failure_code="path_outside_workspace",
            recovery_hint=_outside_workspace_hint(boundary, context),
        )
    if is_protected_path(absolute, context):
        raise _protected_path_error(raw)
    constraint = context.write_constraint
    if write and constraint is not None and constraint.allowed_paths is not None:
        allowed = {
            Path(os.path.abspath(os.path.normpath(p if p.is_absolute() else cwd / p)))
            for p in constraint.allowed_paths
        }
        if absolute not in allowed:
            raise ToolError(f"Write path is not allowed for this operation: {raw}")
    display = _display(absolute, cwd)
    # On Windows, realpath also rewrites mapped drives and short names, so a changed
    # path does not mean a link; Windows keeps its own junction and link rejection.
    if (follow_links or write) and os.name != "nt":
        resolved = Path(os.path.realpath(absolute))
        if resolved != absolute:
            _check_resolved_target(resolved, raw, boundary, context)
            if write:
                raise ToolError(
                    f"Path goes through a symbolic link: {raw}",
                    failure_code="invalid_arguments",
                    retryable=True,
                    recovery_hint=(
                        f"Write to the link's target instead: {_display(resolved, cwd)}"
                    ),
                )
            absolute = resolved
    return SecureToolPath(absolute, raw, display)


def _protected_path_error(raw: str) -> ToolError:
    # Only the requested name is safe to echo, even for a symlink target.
    return ToolError(
        f"Access to protected path denied: {raw}",
        failure_code="policy_denied",
        retryable=False,
        recovery_hint=(
            "Use a non-sensitive example or ask for non-sensitive configuration details. "
            "Do not retry this path through another tool."
        ),
    )


def _check_resolved_target(resolved: Path, raw: str, boundary: Path, context: ToolContext) -> None:
    # Errors name only the path the caller gave, never the target it resolves to.
    if not context.allow_outside_cwd and context.boundary_for(resolved) is None:
        raise ToolError(
            f"Symbolic link points outside the workspace: {raw}",
            failure_code="path_outside_workspace",
            recovery_hint=_outside_workspace_hint(boundary, context),
        )
    if is_protected_path(resolved, context):
        raise _protected_path_error(raw)


def _outside_workspace_hint(boundary: Path, context: ToolContext) -> str:
    if context.scratch_root is None:
        return f"Use a path inside {boundary}."
    return (
        f"Use a path inside {boundary}, or inside the scratch folder {context.scratch_root} "
        "for files that do not belong to the project."
    )


def _display(path: Path, cwd: Path) -> str:
    try:
        return str(path.relative_to(cwd))
    except ValueError:
        return str(path)


def missing_path_error(display: str) -> ToolError:
    """Suggest a bounded lookup without reading siblings or turning input into a glob.

    Args:
        display (str): Requested path as shown to the caller.

    Returns:
        ToolError: A retryable missing-path error with native tool guidance.
    """
    name = os.path.basename(display)
    lookup = "find with a narrow filename pattern"
    if re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,79}", name):
        lookup = f'find with pattern="{name}"'
    return ToolError(
        f"File does not exist: {display}",
        failure_code="not_found",
        retryable=True,
        recovery_hint=(
            f"Use {lookup}, max_results=10 or ls on the nearest known directory. "
            "Confirm the path with read before editing. Do not guess a write target."
        ),
    )


def _require_supported() -> None:
    if not _SUPPORTED:
        raise ToolError(
            "Secure filesystem traversal is unavailable on this platform; access denied"
        )


def _open_windows_directory_guards(directory: Path) -> list[int]:
    from wisp.skills.filesystem import open_windows_skill_directory_guard

    guards: list[int] = []
    current = Path(directory.anchor)
    try:
        guards.append(open_windows_skill_directory_guard(current))
        for part in _parts(directory):
            current /= part
            guards.append(open_windows_skill_directory_guard(current))
    except BaseException:
        _close_windows_guards(guards)
        raise
    return guards


def _close_windows_guards(guards: list[int]) -> None:
    from wisp.skills.filesystem import close_windows_handle

    for guard in reversed(guards):
        close_windows_handle(guard)


@contextmanager
def open_windows_parent(path: SecureToolPath, *, create: bool = False) -> Iterator[Path]:
    """Hold verified Windows handles for every target ancestor."""

    if os.name != "nt":
        raise ToolError("Windows guarded parent access is unavailable on this platform")
    from wisp.skills.filesystem import open_windows_skill_directory_guard

    parts = _parts(path.path)
    if not parts:
        raise ToolError(f"Path has no file name: {path.selected}")
    current = Path(path.path.anchor)
    guards: list[int] = []
    try:
        guards.append(open_windows_skill_directory_guard(current))
        for part in parts[:-1]:
            current /= part
            if create:
                try:
                    current.mkdir()
                except FileExistsError:
                    pass
            guards.append(open_windows_skill_directory_guard(current))
        yield current
    except OSError as exc:
        if exc.errno == errno.ENOENT:
            raise missing_path_error(path.display) from exc
        raise ToolError(f"Could not securely open parent for {path.display}: {exc}") from exc
    finally:
        _close_windows_guards(guards)


def _parts(path: Path) -> tuple[str, ...]:
    anchor = Path(path.anchor)
    try:
        return path.relative_to(anchor).parts
    except ValueError as exc:  # pragma: no cover - defensive for unusual Path implementations
        raise ToolError(f"Could not anchor filesystem path: {path}") from exc


def _open_root(path: Path, *, readable: bool = False) -> int:
    _require_supported()
    try:
        return os.open(path.anchor, _DIRECTORY_FLAGS if readable else _TRAVERSAL_FLAGS)
    except OSError as exc:
        raise ToolError(f"Could not open filesystem root for {path}: {exc}") from exc


def _open_child_directory(
    parent_fd: int,
    name: str,
    *,
    display: str,
    readable: bool = False,
) -> int:
    try:
        return os.open(
            name,
            _DIRECTORY_FLAGS if readable else _TRAVERSAL_FLAGS,
            dir_fd=parent_fd,
        )
    except OSError as exc:
        if exc.errno in {errno.ELOOP, errno.ENOTDIR}:
            raise ToolError(f"Path contains a symbolic link or non-directory: {display}") from exc
        if exc.errno == errno.ENOENT:
            raise missing_path_error(display) from exc
        raise ToolError(f"Could not open directory {display}: {exc}") from exc


@contextmanager
def open_parent(path: SecureToolPath, *, create: bool = False) -> Iterator[OpenParent]:
    """Open and hold every ancestor of ``path`` without following links."""

    parts = _parts(path.path)
    if not parts:
        raise ToolError(f"Path has no file name: {path.selected}")
    current = _open_root(path.path)
    walked = Path(path.path.anchor)
    try:
        for part in parts[:-1]:
            walked /= part
            if create:
                try:
                    os.mkdir(part, 0o777, dir_fd=current)
                except FileExistsError:
                    pass
                except OSError as exc:
                    raise ToolError(f"Could not create directory {walked}: {exc}") from exc
            child = _open_child_directory(current, part, display=path.display)
            os.close(current)
            current = child
        yield OpenParent(path, current, parts[-1])
    finally:
        os.close(current)


def open_regular_file_at(
    parent_descriptor: int,
    leaf: str,
    *,
    display: str,
    expected_identity: tuple[int, int],
) -> int:
    """Open a regular file relative to an already-authorized directory.

    The caller must keep ``parent_descriptor`` open, apply path policy before
    calling this helper, and close the returned descriptor. The leaf is opened
    without following symbolic links and checked again after opening so a
    replacement between enumeration and ``open`` is rejected.

    Args:
        parent_descriptor: Live descriptor for the authorized parent directory.
        leaf: Single untrusted directory-entry name to open.
        display: Path text used in errors.
        expected_identity: ``(st_dev, st_ino)`` from the no-follow stat taken during
            enumeration.

    Returns:
        A live descriptor for the regular file, owned by the caller.

    Raises:
        OSError: The leaf cannot be opened or changed since enumeration.
        ToolError: The opened leaf is not a regular file.
    """

    descriptor = os.open(leaf, _FILE_FLAGS, dir_fd=parent_descriptor)
    try:
        opened_stat = os.fstat(descriptor)
        if (opened_stat.st_dev, opened_stat.st_ino) != expected_identity:
            raise FileNotFoundError(errno.ENOENT, f"File changed while opening: {display}")
        if not stat.S_ISREG(opened_stat.st_mode):
            raise ToolError(f"Not a regular file: {display}")
    except BaseException:
        os.close(descriptor)
        raise
    return descriptor


@contextmanager
def open_file(path: SecureToolPath) -> Iterator[int]:
    """Open a regular file through a stable parent descriptor."""

    if os.name == "nt":
        from wisp.skills.filesystem import open_path_file, resolved_open_file

        try:
            guards = _open_windows_directory_guards(path.path.parent)
        except OSError as exc:
            if exc.errno == errno.ENOENT:
                raise missing_path_error(path.display) from exc
            raise ToolError(f"Could not securely open file {path.display}: {exc}") from exc
        descriptor = -1
        try:
            descriptor = open_path_file(path.path)
            if resolved_open_file(descriptor, path=path.path) != path.path.resolve(strict=False):
                raise ToolError(f"File changed while opening: {path.selected}")
            if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                raise ToolError(f"Not a regular file: {path.display}")
            yield descriptor
        except OSError as exc:
            if exc.errno == errno.ENOENT:
                raise missing_path_error(path.display) from exc
            raise ToolError(f"Could not securely open file {path.display}: {exc}") from exc
        finally:
            if descriptor >= 0:
                os.close(descriptor)
            _close_windows_guards(guards)
        return

    with open_parent(path) as parent:
        try:
            descriptor = os.open(parent.leaf, _FILE_FLAGS, dir_fd=parent.fd)
        except FileNotFoundError as exc:
            raise missing_path_error(path.display) from exc
        except OSError as exc:
            if exc.errno in {errno.ELOOP, errno.ENOTDIR}:
                raise ToolError(f"Symbolic links are not allowed: {path.selected}") from exc
            raise ToolError(f"Could not open file {path.display}: {exc}") from exc
        try:
            if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                raise ToolError(f"Not a regular file: {path.display}")
            yield descriptor
        finally:
            os.close(descriptor)


@contextmanager
def open_directory(path: SecureToolPath) -> Iterator[int | Path]:
    """Open a directory without following any selected component."""

    if os.name == "nt":
        try:
            guards = _open_windows_directory_guards(path.path)
        except OSError as exc:
            if exc.errno == errno.ENOENT:
                raise missing_path_error(path.display) from exc
            raise ToolError(f"Could not securely open directory {path.display}: {exc}") from exc
        try:
            yield path.path
        finally:
            _close_windows_guards(guards)
        return

    parts = _parts(path.path)
    current = _open_root(path.path, readable=not parts)
    try:
        for index, part in enumerate(parts):
            child = _open_child_directory(
                current,
                part,
                display=path.display,
                readable=index == len(parts) - 1,
            )
            os.close(current)
            current = child
        yield current
    finally:
        os.close(current)


def stat_leaf(parent: OpenParent) -> os.stat_result | None:
    """Stat a leaf without following it, returning None when absent."""

    try:
        return os.stat(parent.leaf, dir_fd=parent.fd, follow_symlinks=False)
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise ToolError(f"Could not inspect path {parent.path.display}: {exc}") from exc


def file_version(info: os.stat_result) -> tuple[int, int, int, int, int]:
    """Return fields used to reject stale atomic publications."""

    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


__all__ = [
    "OpenParent",
    "SecureToolPath",
    "file_version",
    "open_directory",
    "open_file",
    "open_parent",
    "open_windows_parent",
    "secure_tool_path",
    "stat_leaf",
]
