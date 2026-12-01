"""Project trust boundary.

Wisp records, per project directory, whether the user has trusted it. Trusting a
project is the prerequisite for loading project-local or executable resources
(context files, project extensions) — an untrusted project is still fully usable,
it simply does not have its local configuration ingested.

The trust record is **global**: it lives at ``~/.wisp/trust.json`` and is keyed by
the canonical (resolved, absolute) project path. It is deliberately never read from
the project directory — otherwise an untrusted project could mark *itself* trusted
and defeat the boundary. This mirrors editor "workspace trust" models.

No decision is kept for a broad folder such as the home folder (see
:mod:`wisp.trust.scope`): trusting it would extend to everything below it. Such a
folder always reads as undecided, so every session asks again, and recording a
decision for it is refused.

The store degrades gracefully: a missing file means "nothing trusted yet", and a
malformed file is treated the same way (with a warning) rather than crashing
startup. Writes are atomic (temp file + rename) so a crash mid-write cannot corrupt
the registry.
"""

from __future__ import annotations

import json
import os
import stat
import sys
import threading
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from datetime import UTC, datetime
from functools import partial
from pathlib import Path
from uuid import uuid4
from weakref import WeakValueDictionary

from wisp.trust.scope import BROAD_FOLDER_DESCRIPTION, is_broad_root

GLOBAL_TRUST_PATH = Path("~/.wisp/trust.json")

_PRIVATE_FILE_MODE = 0o600
_TRUSTY_ENV_VALUES = frozenset({"1", "true", "yes", "on", "trust"})
_FALSY_ENV_VALUES = frozenset({"0", "false", "no", "off", "untrust"})


class _TrustFileState:
    def __init__(self) -> None:
        self.lock = threading.Lock()


_TRUST_FILE_STATES_GUARD = threading.Lock()
_TRUST_FILE_STATES: WeakValueDictionary[Path, _TrustFileState] = WeakValueDictionary()


def _trust_file_state(path: Path) -> _TrustFileState:
    key = Path(os.path.abspath(path.expanduser()))
    with _TRUST_FILE_STATES_GUARD:
        state = _TRUST_FILE_STATES.get(key)
        if state is None:
            state = _TrustFileState()
            _TRUST_FILE_STATES[key] = state
        return state


class BroadRootTrustError(ValueError):
    """Trust cannot be recorded for a broad folder such as the home folder."""


def trust_override_from_env() -> bool | None:
    """Return the explicit, process-environment trust override, if present.

    This is deliberately defined at the trust boundary rather than in a frontend
    module so RPC and in-process integrations apply identical safe startup rules.
    """

    raw = os.environ.get("WISP_TRUST")
    if raw is None:
        return None
    value = raw.strip().lower()
    if value in _TRUSTY_ENV_VALUES:
        return True
    if value in _FALSY_ENV_VALUES:
        return False
    return None


def trusted_noninteractive(project_path: Path, *, trust_path: Path | None = None) -> bool:
    """Return a safe startup trust decision without prompting.

    Only an explicit environment override or an existing global trust record can
    grant trust. An undecided project fails closed until an integration answers a
    ``trust.requested`` event.
    """

    override = trust_override_from_env()
    if override is not None:
        return override
    return is_trusted(project_path, trust_path=trust_path) is True


def _default_trust_path() -> Path:
    """Return the location of the global trust store.

    Defaults to :data:`GLOBAL_TRUST_PATH` (``~/.wisp/trust.json``). ``WISP_TRUST_FILE``
    relocates it, but only when the override is **absolute**: a *relative* value (e.g.
    ``WISP_TRUST_FILE=.wisp/trust.json``) resolves against the current project
    directory, which would let a repo ship its own ``trust.json`` and mark itself
    trusted — the exact self-trust bypass this boundary exists to prevent. A relative
    override is rejected (with a warning) in favor of the global store.

    The chosen path is canonicalized (symlinks and ``..`` collapsed) so reads and
    writes always agree on one unambiguous location, regardless of how it was spelled.
    An absolute override is otherwise honored as-is: pointing it at a repo-controlled
    location is a deliberate user action, not something the project can trigger.
    """

    candidate = GLOBAL_TRUST_PATH
    if env_path := os.environ.get("WISP_TRUST_FILE"):
        override = Path(env_path)
        if override.is_absolute():
            candidate = override
        else:
            _warn(
                f"ignoring relative WISP_TRUST_FILE={env_path!r}: the trust store must be an "
                "absolute path so a project cannot supply its own; using the global store"
            )
    return candidate.expanduser().resolve(strict=False)


def _resolve_trust_path(trust_path: Path | None) -> Path:
    selected = trust_path if trust_path is not None else _default_trust_path()
    return selected.expanduser().resolve(strict=False)


def _canonical_key(project_path: Path) -> str:
    """Return the canonical registry key for a project directory.

    Resolving collapses ``.``/``..`` and dereferences symlinks so that every way
    of naming the same directory maps to a single key.
    """

    return project_path.expanduser().resolve(strict=False).as_posix()


def is_trusted(project_path: Path, *, trust_path: Path | None = None) -> bool | None:
    """Return the recorded trust decision for ``project_path``.

    ``True``/``False`` is an explicit prior decision; ``None`` means undecided (no
    record yet), which callers surface as a first-run prompt. A broad folder is
    always undecided, whatever an older release recorded for it.
    """

    if is_broad_root(project_path):
        return None
    records = _load_trust_records(_resolve_trust_path(trust_path))
    entry = records.get(_canonical_key(project_path))
    if not isinstance(entry, dict):
        return None
    trusted = entry.get("trusted")
    return trusted if isinstance(trusted, bool) else None


def ignored_broad_root_trust(project_path: Path, *, trust_path: Path | None = None) -> bool:
    """Return whether a trust record saved for a broad folder is being ignored.

    Older releases could record trust for the home folder. Callers use this to
    tell the user that it no longer applies and how to remove it.

    Args:
        project_path (Path): Project directory.
        trust_path (Path | None): Trust store; defaults to the global one.

    Returns:
        bool: True when ``project_path`` is broad and has a trust record.
    """

    if not is_broad_root(project_path):
        return False
    records = _load_trust_records(_resolve_trust_path(trust_path))
    return _canonical_key(project_path) in records


def record_trust(
    project_path: Path,
    trusted: bool,
    *,
    trust_path: Path | None = None,
) -> None:
    """Persist a trust decision for ``project_path`` to the global registry.

    Updates are serialized under a per-path thread lock and an interprocess file
    lock so concurrent threads or Wisp processes never lose each other's
    decisions, and written via a unique temp file plus atomic ``os.replace``.

    Raises:
        BroadRootTrustError: ``project_path`` is a broad folder; decide for this
            session only instead.
    """

    if is_broad_root(project_path):
        raise BroadRootTrustError(
            f"trust is not saved for {project_path}: it is {BROAD_FOLDER_DESCRIPTION}, "
            "so Wisp asks each session"
        )
    path = _resolve_trust_path(trust_path)
    key = _canonical_key(project_path)
    with _trust_file_lock(path):
        records = _load_trust_records(path)
        records[key] = {
            "trusted": trusted,
            "decided_at": datetime.now(UTC).isoformat(),
        }
        _write_trust_records(path, records)


def forget_trust(project_path: Path, *, trust_path: Path | None = None) -> bool:
    """Remove any persisted trust decision for ``project_path``.

    Returns ``True`` when a record existed and was removed. Removing the record
    restores the undecided state, so an interactive entrypoint can prompt again on
    a later run.
    """

    path = _resolve_trust_path(trust_path)
    key = _canonical_key(project_path)
    with _trust_file_lock(path):
        records = _load_trust_records(path)
        if key not in records:
            return False
        del records[key]
        _write_trust_records(path, records)
        return True


def _load_trust_records(path: Path) -> dict[str, object]:
    """Load the trust registry, returning an empty mapping on any problem.

    A missing file is normal. A file that exists but cannot be parsed is a
    corruption we surface (stderr warning) and then ignore, so a damaged registry
    never blocks startup — it just means nothing is trusted until re-decided.
    """

    try:
        raw = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return {}
    except OSError as exc:
        _warn(f"could not read trust file {path}: {exc}")
        return {}

    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        _warn(f"ignoring malformed trust file {path}: {exc}")
        return {}

    if not isinstance(data, dict):
        _warn(f"ignoring trust file {path}: expected a JSON object")
        return {}
    return data


@contextmanager
def _trust_file_lock(path: Path) -> Iterator[None]:
    state = _trust_file_state(path)
    with state.lock:
        with _interprocess_lock(path):
            yield


@contextmanager
def _interprocess_lock(path: Path) -> Iterator[None]:
    """Serialize trust read-modify-write transactions across Wisp processes."""

    path.parent.mkdir(parents=True, exist_ok=True)
    lock_path = path.with_suffix(f"{path.suffix}.lock")
    try:
        before = lock_path.lstat()
    except FileNotFoundError:
        before = None
    if before is not None and (not stat.S_ISREG(before.st_mode) or before.st_nlink != 1):
        raise OSError(f"Trust lock is not a private regular file: {lock_path}")
    flags = os.O_CREAT | os.O_RDWR
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    fd = os.open(lock_path, flags, _PRIVATE_FILE_MODE)
    unlock: Callable[[], object] | None = None
    try:
        info = os.fstat(fd)
        current = lock_path.lstat()
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_nlink != 1
            or current.st_nlink != 1
            or (info.st_dev, info.st_ino) != (current.st_dev, current.st_ino)
            or (before is not None and (info.st_dev, info.st_ino) != (before.st_dev, before.st_ino))
        ):
            raise OSError(f"Trust lock changed while being opened: {lock_path}")
        if os.name == "posix":
            os.fchmod(fd, _PRIVATE_FILE_MODE)
            import fcntl

            fcntl.flock(fd, fcntl.LOCK_EX)
            unlock = partial(fcntl.flock, fd, fcntl.LOCK_UN)
        elif os.name == "nt":
            import msvcrt

            os.lseek(fd, 0, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_LOCK, 1)  # type: ignore[attr-defined]
            unlock = partial(
                msvcrt.locking,  # type: ignore[attr-defined]
                fd,
                msvcrt.LK_UNLCK,  # type: ignore[attr-defined]
                1,
            )
        yield
    finally:
        if unlock is not None:
            unlock()
        os.close(fd)


def _write_trust_records(path: Path, records: dict[str, object]) -> None:
    """Atomically write the trust registry (unique temp file + fsync + replace)."""

    path.parent.mkdir(parents=True, exist_ok=True)
    data = (json.dumps(records, indent=2, sort_keys=True) + "\n").encode("utf-8")
    temp_path = path.with_name(f".{path.name}.{uuid4().hex}.tmp")
    flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    fd = -1
    signature: tuple[int, int] | None = None
    try:
        fd = os.open(temp_path, flags, _PRIVATE_FILE_MODE)
        info = os.fstat(fd)
        signature = (info.st_dev, info.st_ino)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise OSError(f"Trust temporary file is not private: {temp_path}")
        if os.name == "posix":
            os.fchmod(fd, _PRIVATE_FILE_MODE)
        _write_all(fd, data)
        os.fsync(fd)
        os.close(fd)
        fd = -1
        os.replace(temp_path, path)
        signature = None
        _sync_directory(path.parent)
    finally:
        if fd != -1:
            os.close(fd)
        if signature is not None:
            _unlink_if_same_file(temp_path, signature)


def _write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    while view:
        written = os.write(fd, view)
        if written == 0:
            raise OSError("Trust write made no progress")
        view = view[written:]


def _sync_directory(path: Path) -> None:
    if os.name != "posix":
        return
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)
    fd = os.open(path, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _unlink_if_same_file(path: Path, expected: tuple[int, int]) -> None:
    try:
        info = path.lstat()
    except OSError:
        return
    if stat.S_ISREG(info.st_mode) and (info.st_dev, info.st_ino) == expected:
        try:
            path.unlink()
        except OSError:
            pass


def _warn(message: str) -> None:
    print(f"wisp: warning: {message}", file=sys.stderr)
