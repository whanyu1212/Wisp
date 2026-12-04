"""Safe git repository fetching and symlink-free bounded tree materialization."""

from __future__ import annotations

import errno
import hashlib
import os
import re
import shutil
import stat
import subprocess
import time
from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import unquote, urlparse
from uuid import uuid4

from wisp.plugins.manifests import (
    is_link_like,
    redact_url_credentials,
    resolve_contained_path,
    validate_git_ref,
    validate_git_sha,
    validate_git_url,
    validate_github_repo,
    validate_relative_subpath,
)
from wisp.plugins.models import (
    DEFAULT_GIT_TIMEOUT_SECONDS,
    MAX_PLUGIN_DEPTH,
    MAX_PLUGIN_FILES,
    MAX_PLUGIN_SINGLE_FILE_BYTES,
    MAX_PLUGIN_TOTAL_BYTES,
    MarketplaceSourceSpec,
    PluginFetchError,
    PluginSecurityError,
    PluginValidationError,
)
from wisp.plugins.store import (
    ensure_private_directory,
    sync_directory,
    validate_rev_token,
    write_all,
)

_GITHUB_SHORTHAND_PATTERN = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$")
_DRIVE_PREFIX_PATTERN = re.compile(r"^[A-Za-z]:[\\/]")
_USERINFO_URL_PATTERN = re.compile(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([^/@\s]+)@")
_OPEN_READ_FLAGS = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
_OPEN_WRITE_FLAGS = os.O_CREAT | os.O_EXCL | os.O_WRONLY | getattr(os, "O_NOFOLLOW", 0)
_PRIVATE_FILE_MODE = 0o600
_PRIVATE_EXEC_MODE = 0o700
_CHUNK_BYTES = 64 * 1024


class _GitCommandFailedError(PluginFetchError):
    """Git ran and exited non-zero (distinguished from timeout / missing binary)."""


@dataclass(frozen=True, slots=True)
class MaterializedTree:
    """Summary of a symlink-free materialized plugin or marketplace directory."""

    path: Path
    commit_sha: str
    file_count: int
    total_bytes: int
    content_sha256: str


def parse_marketplace_source(
    raw: object,
    *,
    ref: str | None = None,
    base_dir: Path | None = None,
) -> MarketplaceSourceSpec:
    """Parse a marketplace source string into a normalized ``MarketplaceSourceSpec``.

    Supports local directory paths, ``file://`` URLs, GitHub ``owner/repo``
    shorthand, and ``https://`` / ``ssh://`` / ``git@host:path`` git URLs.
    """

    if not isinstance(raw, str) or not raw.strip():
        raise PluginValidationError("Marketplace source must be a non-empty string")
    candidate = raw.strip()
    if candidate.startswith("-"):
        raise PluginSecurityError(
            f"Marketplace source must not start with '-': {redact_url_credentials(candidate)!r}"
        )
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in candidate):
        raise PluginSecurityError("Marketplace source contains control characters")

    validated_ref = validate_git_ref(ref) if ref is not None else None

    if candidate.lower().startswith("file://"):
        parsed = urlparse(candidate)
        if parsed.netloc not in {"", "localhost"}:
            redacted = redact_url_credentials(candidate)
            raise PluginValidationError(
                f"file:// marketplace URL must refer to localhost: {redacted!r}"
            )
        decoded_path = unquote(parsed.path)
        if not decoded_path or any(ord(ch) < 32 or ord(ch) == 127 for ch in decoded_path):
            raise PluginSecurityError("Marketplace file:// URL contains invalid control characters")
        expanded = Path(decoded_path).expanduser()
        if is_link_like(expanded):
            raise PluginSecurityError(f"Marketplace path must not be a symlink: {expanded}")
        local_path = os.path.abspath(str(expanded))
        return MarketplaceSourceSpec(
            kind="local",
            raw=candidate,
            local_path=local_path,
            ref=validated_ref,
        )

    if _looks_like_local_path(candidate, base_dir=base_dir):
        expanded = Path(candidate).expanduser()
        target = expanded if expanded.is_absolute() or base_dir is None else base_dir / expanded
        if is_link_like(target):
            raise PluginSecurityError(f"Marketplace path must not be a symlink: {target}")
        local_path = os.path.abspath(str(target))
        return MarketplaceSourceSpec(
            kind="local",
            raw=candidate,
            local_path=local_path,
            ref=validated_ref,
        )

    if ":" not in candidate and _GITHUB_SHORTHAND_PATTERN.fullmatch(candidate):
        repo = validate_github_repo(candidate, field_name="marketplace source")
        return MarketplaceSourceSpec(
            kind="github",
            raw=candidate,
            repo=repo,
            url=f"https://github.com/{repo}.git",
            ref=validated_ref,
        )

    url = validate_git_url(candidate, allow_local=False, field_name="marketplace source")
    return MarketplaceSourceSpec(
        kind="git",
        raw=candidate,
        url=url,
        ref=validated_ref,
    )


def resolve_local_git_head(
    path: Path,
    *,
    timeout: float = DEFAULT_GIT_TIMEOUT_SECONDS,
) -> str | None:
    """Return the 40-char HEAD SHA if ``path`` is a git repository, else ``None``."""

    if not (path / ".git").exists():
        return None
    try:
        output = _run_git_text(
            ("rev-parse", "HEAD"),
            cwd=path,
            timeout=timeout,
            allow_local_protocol=True,
        )
    except PluginFetchError:
        return None
    try:
        return validate_git_sha(output)
    except PluginValidationError:
        return None


@contextmanager
def fetch_git_repo(
    url: str,
    *,
    ref: str | None = None,
    sha: str | None = None,
    subdir: str | None = None,
    allow_local: bool = False,
    timeout: float = DEFAULT_GIT_TIMEOUT_SECONDS,
) -> Iterator[tuple[Path, str]]:
    """Safely clone/fetch a git repository into a temporary staging directory.

    Inspects ``git ls-tree`` before checkout to reject committed symlinks (mode
    ``120000``) and submodules (mode ``160000``), and verifies SHA pinning.

    Yields:
        tuple[Path, str]: ``(checked_out_root, resolved_40char_sha)`` within a
            temporary directory cleaned up on exit.
    """

    validated_url = validate_git_url(url, allow_local=allow_local, field_name="git url")
    validated_ref = validate_git_ref(ref) if ref is not None else None
    validated_sha = validate_git_sha(sha) if sha is not None else None
    validated_subdir = (
        validate_relative_subpath(subdir, field_name="subdir", allow_dot=False)
        if subdir is not None
        else None
    )

    deadline = time.monotonic() + timeout
    with TemporaryDirectory(prefix="wisp-plugin-fetch-") as tmpdir:
        stage = Path(tmpdir) / "repo"
        _prepare_checkout_stage(
            stage,
            url=validated_url,
            ref=validated_ref,
            sha=validated_sha,
            allow_local=allow_local,
            deadline=deadline,
        )
        resolved_sha = validate_git_sha(
            _run_git_text(
                ("rev-parse", "HEAD"),
                cwd=stage,
                timeout=_remaining_timeout(deadline, timeout),
                allow_local_protocol=allow_local,
            )
        )
        if validated_sha is not None and resolved_sha != validated_sha:
            raise PluginFetchError(
                f"Fetched commit {resolved_sha} does not match pinned SHA {validated_sha}"
            )

        _verify_tree_entries_safe(
            stage,
            subdir=validated_subdir,
            allow_local=allow_local,
            deadline=deadline,
            total_timeout=timeout,
        )

        if validated_subdir is not None:
            checkout_args = [
                "-c",
                "core.symlinks=false",
                "checkout",
                "HEAD",
                "--",
                validated_subdir,
            ]
        else:
            checkout_args = ["-c", "core.symlinks=false", "checkout", "--detach", "HEAD"]
        _run_git(
            checkout_args,
            cwd=stage,
            timeout=_remaining_timeout(deadline, timeout),
            allow_local_protocol=allow_local,
        )

        if validated_subdir is not None:
            target = resolve_contained_path(stage, validated_subdir, field_name="subdir")
            if not target.is_dir():
                raise PluginFetchError(
                    f"Requested plugin subdirectory does not exist: {validated_subdir!r}"
                )
            yield target, resolved_sha
        else:
            yield stage, resolved_sha


def materialize_into_parent(
    source_dir: Path,
    parent_dir: Path,
    *,
    fixed_rev: str | None = None,
    include_digest_in_rev: bool = False,
    max_files: int = MAX_PLUGIN_FILES,
    max_total_bytes: int = MAX_PLUGIN_TOTAL_BYTES,
    max_file_bytes: int = MAX_PLUGIN_SINGLE_FILE_BYTES,
    max_depth: int = MAX_PLUGIN_DEPTH,
) -> tuple[Path, str, int, int, str, bool]:
    """Materialize ``source_dir`` once into ``parent_dir/<rev>`` without symlinks.

    When ``fixed_rev`` is ``None``, ``rev`` is derived as ``local-<digest[:16]>``
    from the single-pass tree copy so content and revision never diverge. When
    ``fixed_rev`` is set and ``include_digest_in_rev`` is true, the directory name
    combines both ``<fixed_rev>-<digest[:12]>`` so switching subdirectories at
    the same commit SHA never serves a stale cache directory.

    Returns:
        tuple[Path, str, int, int, str, bool]:
            ``(dest_dir, rev, file_count, total_bytes, content_sha256, already_existed)``.
    """

    if is_link_like(source_dir):
        raise PluginSecurityError(f"Source directory must not be a symlink: {source_dir}")
    if not source_dir.is_dir():
        raise PluginValidationError(f"Source path is not a directory: {source_dir}")
    validated_fixed_rev = validate_rev_token(fixed_rev) if fixed_rev is not None else None

    ensure_private_directory(parent_dir)
    staging_dir = parent_dir / f".stage.{uuid4().hex}.tmp"
    staging_dir.mkdir(mode=_PRIVATE_EXEC_MODE)

    try:
        file_count, total_bytes, digest = _copy_bounded_tree(
            source_dir,
            staging_dir,
            max_files=max_files,
            max_total_bytes=max_total_bytes,
            max_file_bytes=max_file_bytes,
            max_depth=max_depth,
        )
        sync_directory(staging_dir)
        if validated_fixed_rev is not None:
            rev = (
                validate_rev_token(f"{validated_fixed_rev[:40]}-{digest[:12]}")
                if include_digest_in_rev
                else validated_fixed_rev
            )
        else:
            rev = f"local-{digest[:16]}"
        dest_dir = parent_dir / rev
        already_existed = _promote_staging_dir(staging_dir, dest_dir)
        sync_directory(parent_dir)
        return dest_dir, rev, file_count, total_bytes, digest, already_existed
    except BaseException:
        shutil.rmtree(staging_dir, ignore_errors=True)
        raise


def materialize_directory(
    source_dir: Path,
    dest_dir: Path,
    *,
    max_files: int = MAX_PLUGIN_FILES,
    max_total_bytes: int = MAX_PLUGIN_TOTAL_BYTES,
    max_file_bytes: int = MAX_PLUGIN_SINGLE_FILE_BYTES,
    max_depth: int = MAX_PLUGIN_DEPTH,
) -> tuple[int, int, str]:
    """Copy ``source_dir`` into ``dest_dir`` without symlinks and within strict bounds.

    Writes into a sibling temporary directory first and promotes atomically. If
    ``dest_dir`` already exists as a valid non-symlink directory (immutable cache
    hit), the staging copy is discarded and the verified stats are returned.

    Returns:
        tuple[int, int, str]: ``(file_count, total_bytes, content_sha256)``.

    Raises:
        PluginSecurityError: On symlinks, junctions, non-regular files, or
            exceeded file/byte/depth limits.
    """

    if is_link_like(source_dir):
        raise PluginSecurityError(f"Source directory must not be a symlink: {source_dir}")
    if not source_dir.is_dir():
        raise PluginValidationError(f"Source path is not a directory: {source_dir}")
    if is_link_like(dest_dir):
        raise PluginSecurityError(f"Destination path must not be a symlink: {dest_dir}")
    if dest_dir.exists() and not dest_dir.is_dir():
        raise PluginSecurityError(f"Destination path exists and is not a directory: {dest_dir}")

    ensure_private_directory(dest_dir.parent)
    staging_dir = dest_dir.parent / f".{dest_dir.name}.{uuid4().hex}.tmp"
    staging_dir.mkdir(mode=_PRIVATE_EXEC_MODE)

    try:
        file_count, total_bytes, digest = _copy_bounded_tree(
            source_dir,
            staging_dir,
            max_files=max_files,
            max_total_bytes=max_total_bytes,
            max_file_bytes=max_file_bytes,
            max_depth=max_depth,
        )
        sync_directory(staging_dir)
        _promote_staging_dir(staging_dir, dest_dir)
        sync_directory(dest_dir.parent)
        return file_count, total_bytes, digest
    except BaseException:
        shutil.rmtree(staging_dir, ignore_errors=True)
        raise


def _promote_staging_dir(staging_dir: Path, dest_dir: Path) -> bool:
    if is_link_like(dest_dir):
        raise PluginSecurityError(f"Destination path must not be a symlink: {dest_dir}")
    if dest_dir.exists() and not dest_dir.is_dir():
        raise PluginSecurityError(f"Destination path exists and is not a directory: {dest_dir}")
    existed_before = dest_dir.exists()
    try:
        os.replace(staging_dir, dest_dir)
        return existed_before
    except OSError as exc:
        if (
            exc.errno in {errno.EEXIST, errno.ENOTEMPTY, errno.EACCES}
            and dest_dir.exists()
            and not is_link_like(dest_dir)
            and dest_dir.is_dir()
        ):
            shutil.rmtree(staging_dir, ignore_errors=True)
            return True
        raise


def _looks_like_local_path(candidate: str, *, base_dir: Path | None = None) -> bool:
    if candidate in {".", ".."} or candidate.startswith(("/", "./", "../", "~")):
        return True
    if _DRIVE_PREFIX_PATTERN.match(candidate):
        return True
    if "://" in candidate or candidate.startswith("git@"):
        return False
    expanded = Path(candidate).expanduser()
    target = expanded if expanded.is_absolute() or base_dir is None else base_dir / expanded
    return target.exists() or is_link_like(target)


def _remaining_timeout(deadline: float, total_timeout: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise PluginFetchError(f"git command timed out after {total_timeout:.1f}s")
    return remaining


def _prepare_checkout_stage(
    stage: Path,
    *,
    url: str,
    ref: str | None,
    sha: str | None,
    allow_local: bool,
    deadline: float,
) -> None:
    total_timeout = max(0.0, deadline - time.monotonic())
    if sha is not None:
        stage.mkdir(parents=True, exist_ok=True)
        _run_git(
            ("init", "--quiet"),
            cwd=stage,
            timeout=_remaining_timeout(deadline, total_timeout),
            allow_local_protocol=allow_local,
        )
        _run_git(
            ("remote", "add", "origin", "--", url),
            cwd=stage,
            timeout=_remaining_timeout(deadline, total_timeout),
            allow_local_protocol=allow_local,
        )
        try:
            _run_git(
                ("fetch", "--depth", "1", "origin", sha),
                cwd=stage,
                timeout=_remaining_timeout(deadline, total_timeout),
                allow_local_protocol=allow_local,
            )
            _run_git(
                ("update-ref", "HEAD", sha),
                cwd=stage,
                timeout=_remaining_timeout(deadline, total_timeout),
                allow_local_protocol=allow_local,
            )
            return
        except _GitCommandFailedError:
            shutil.rmtree(stage, ignore_errors=True)

        clone_args = ["clone", "--no-checkout"]
        if ref is not None:
            clone_args.extend(("--branch", ref))
        clone_args.extend(("--", url, str(stage)))
        _run_git(
            clone_args,
            cwd=None,
            timeout=_remaining_timeout(deadline, total_timeout),
            allow_local_protocol=allow_local,
        )
        _run_git(
            ("update-ref", "--no-deref", "HEAD", sha),
            cwd=stage,
            timeout=_remaining_timeout(deadline, total_timeout),
            allow_local_protocol=allow_local,
        )
        return

    clone_args = ["clone", "--depth", "1", "--no-checkout"]
    if ref is not None:
        clone_args.extend(("--branch", ref))
    clone_args.extend(("--", url, str(stage)))
    _run_git(
        clone_args,
        cwd=None,
        timeout=_remaining_timeout(deadline, total_timeout),
        allow_local_protocol=allow_local,
    )


def _verify_tree_entries_safe(
    repo_dir: Path,
    *,
    subdir: str | None,
    allow_local: bool,
    deadline: float,
    total_timeout: float,
) -> None:
    args = ["ls-tree", "-r", "-z", "HEAD"]
    if subdir is not None:
        args.extend(("--", subdir))
    raw = _run_git(
        args,
        cwd=repo_dir,
        timeout=_remaining_timeout(deadline, total_timeout),
        allow_local_protocol=allow_local,
    )
    for entry in raw.split(b"\x00"):
        if not entry:
            continue
        header, _, path_bytes = entry.partition(b"\t")
        mode_bytes = header.split(b" ", 1)[0]
        rel_path = path_bytes.decode("utf-8", errors="replace")
        if mode_bytes == b"120000":
            raise PluginSecurityError(
                f"Repository contains a symlink entry, which plugins forbid: {rel_path!r}"
            )
        if mode_bytes == b"160000":
            raise PluginSecurityError(
                f"Repository contains a git submodule entry, which plugins forbid: {rel_path!r}"
            )


def _copy_bounded_tree(
    source_root: Path,
    dest_root: Path,
    *,
    max_files: int,
    max_total_bytes: int,
    max_file_bytes: int,
    max_depth: int,
) -> tuple[int, int, str]:
    copied_files: list[tuple[str, bool, int, str]] = []
    total_bytes = 0

    def _walk(src_dir: Path, dst_dir: Path, rel_parts: tuple[str, ...]) -> None:
        nonlocal total_bytes
        if len(rel_parts) > max_depth:
            raise PluginSecurityError(
                f"Plugin directory depth exceeds limit ({max_depth}): {'/'.join(rel_parts)}"
            )
        with os.scandir(src_dir) as entries:
            sorted_entries = sorted(entries, key=lambda item: item.name)
        for entry in sorted_entries:
            name = entry.name
            if not rel_parts and name == ".git":
                continue
            src_entry = Path(entry.path)
            if is_link_like(src_entry):
                raise PluginSecurityError(f"Plugin tree must not contain symlinks: {src_entry}")
            try:
                info = src_entry.lstat()
            except OSError as exc:
                raise PluginSecurityError(
                    f"Could not inspect plugin entry {src_entry}: {exc}"
                ) from exc

            if stat.S_ISLNK(info.st_mode):
                raise PluginSecurityError(f"Plugin tree must not contain symlinks: {src_entry}")

            child_parts = (*rel_parts, name)
            dst_entry = dst_dir / name
            if stat.S_ISDIR(info.st_mode):
                if len(child_parts) > max_depth:
                    raise PluginSecurityError(
                        f"Plugin directory depth exceeds limit ({max_depth}): "
                        + "/".join(child_parts)
                    )
                dst_entry.mkdir(mode=_PRIVATE_EXEC_MODE)
                _walk(src_entry, dst_entry, child_parts)
                continue

            if not stat.S_ISREG(info.st_mode):
                raise PluginSecurityError(
                    f"Plugin tree contains unsupported non-regular file: {src_entry}"
                )

            if len(copied_files) + 1 > max_files:
                raise PluginSecurityError(f"Plugin exceeds maximum file count limit ({max_files})")

            remaining_total = max_total_bytes - total_bytes
            copied_bytes, file_sha256, is_exec = _copy_regular_file(
                src_entry,
                dst_entry,
                max_bytes=min(max_file_bytes, remaining_total),
                max_file_bytes=max_file_bytes,
                max_total_bytes=max_total_bytes,
            )
            total_bytes += copied_bytes
            copied_files.append(("/".join(child_parts), is_exec, copied_bytes, file_sha256))

    _walk(source_root, dest_root, ())

    hasher = hashlib.sha256()
    for rel_posix, is_exec, file_size, file_sha256 in sorted(
        copied_files, key=lambda item: item[0]
    ):
        rel_bytes = rel_posix.encode("utf-8")
        mode_flag = "x" if is_exec else "-"
        hasher.update(f"F\x00{len(rel_bytes)}\x00".encode("ascii"))
        hasher.update(rel_bytes)
        hasher.update(f"\x00{mode_flag}\x00{file_size}\x00{file_sha256}\n".encode("ascii"))

    return len(copied_files), total_bytes, hasher.hexdigest()


def _copy_regular_file(
    src_path: Path,
    dst_path: Path,
    *,
    max_bytes: int,
    max_file_bytes: int,
    max_total_bytes: int,
) -> tuple[int, str, bool]:
    try:
        src_fd = os.open(src_path, _OPEN_READ_FLAGS)
    except OSError as exc:
        raise PluginSecurityError(f"Could not safely open plugin file {src_path}: {exc}") from exc

    dst_fd = -1
    try:
        src_info = os.fstat(src_fd)
        if not stat.S_ISREG(src_info.st_mode):
            raise PluginSecurityError(f"Plugin entry changed to non-regular file: {src_path}")
        if src_info.st_size > max_file_bytes:
            raise PluginSecurityError(
                f"Plugin file {src_path.name!r} exceeds single-file size limit "
                f"({max_file_bytes} bytes)"
            )
        if src_info.st_size > max_bytes:
            raise PluginSecurityError(f"Plugin exceeds total size limit ({max_total_bytes} bytes)")

        is_exec = bool(src_info.st_mode & stat.S_IXUSR)
        mode = _PRIVATE_EXEC_MODE if is_exec else _PRIVATE_FILE_MODE
        dst_fd = os.open(dst_path, _OPEN_WRITE_FLAGS, mode)
        file_hasher = hashlib.sha256()
        written_total = 0
        while True:
            chunk = os.read(src_fd, _CHUNK_BYTES)
            if not chunk:
                break
            written_total += len(chunk)
            if written_total > max_file_bytes:
                raise PluginSecurityError(
                    f"Plugin file {src_path.name!r} exceeded size limit while copying"
                )
            if written_total > max_bytes:
                raise PluginSecurityError(
                    f"Plugin exceeded total size limit ({max_total_bytes} bytes) while copying"
                )
            file_hasher.update(chunk)
            write_all(dst_fd, chunk)
        if os.name == "posix":
            os.fchmod(dst_fd, mode)
        os.fsync(dst_fd)
        return written_total, file_hasher.hexdigest(), is_exec
    finally:
        os.close(src_fd)
        if dst_fd != -1:
            os.close(dst_fd)


def _run_git(
    args: Sequence[str],
    *,
    cwd: Path | None,
    timeout: float,
    allow_local_protocol: bool,
) -> bytes:
    if timeout <= 0:
        raise PluginFetchError("git command timed out")
    env = {
        **os.environ,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_LITERAL_PATHSPECS": "1",
        "GIT_ALLOW_PROTOCOL": "https:ssh:file" if allow_local_protocol else "https:ssh",
    }
    command = (
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "submodule.recurse=false",
        *args,
    )
    try:
        result = subprocess.run(
            command,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=False,
            timeout=timeout,
        )
    except FileNotFoundError as exc:
        raise PluginFetchError("git executable is not installed or not on PATH") from exc
    except subprocess.TimeoutExpired as exc:
        raise PluginFetchError(f"git command timed out after {timeout:.1f}s") from exc

    if result.returncode != 0:
        detail = _redact_credentials(result.stderr.decode("utf-8", errors="replace").strip())
        raise _GitCommandFailedError(detail or f"git exited with status {result.returncode}")
    return result.stdout


def _run_git_text(
    args: Sequence[str],
    *,
    cwd: Path | None,
    timeout: float,
    allow_local_protocol: bool,
) -> str:
    return (
        _run_git(
            args,
            cwd=cwd,
            timeout=timeout,
            allow_local_protocol=allow_local_protocol,
        )
        .decode("utf-8", errors="replace")
        .strip()
    )


def _redact_credentials(text: str) -> str:
    return _USERINFO_URL_PATTERN.sub(r"\1<redacted>@", text)
