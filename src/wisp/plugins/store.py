"""Locked, private, atomic persistence for ``~/.wisp/plugins/``."""

from __future__ import annotations

import errno
import hashlib
import json
import os
import re
import stat
import threading
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from functools import partial
from pathlib import Path
from typing import TypeVar
from uuid import uuid4
from weakref import WeakValueDictionary

from pydantic import BaseModel, ValidationError

from wisp.plugins.manifests import is_link_like, validate_plugin_identifier
from wisp.plugins.models import (
    CACHE_DIR_NAME,
    DATA_DIR_NAME,
    INSTALLED_FILENAME,
    MARKETPLACES_DIR_NAME,
    MARKETPLACES_FILENAME,
    PLUGINS_DIR_NAME,
    PROJECT_APPROVALS_FILENAME,
    STORE_LOCK_FILENAME,
    InstalledPluginsRegistry,
    MarketplacesRegistry,
    PluginSecurityError,
    PluginStoreError,
    PluginValidationError,
    ProjectPluginApprovalsRegistry,
)

PRIVATE_DIR_MODE = 0o700
PRIVATE_FILE_MODE = 0o600
MAX_REGISTRY_BYTES = 16 * 1024 * 1024

_REV_TOKEN_PATTERN = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_READ_FILE_FLAGS = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
_ModelT = TypeVar("_ModelT", bound=BaseModel)


class _StoreLockState:
    def __init__(self) -> None:
        self.lock = threading.Lock()


_STORE_LOCK_STATES_GUARD = threading.Lock()
_STORE_LOCK_STATES: WeakValueDictionary[Path, _StoreLockState] = WeakValueDictionary()


def _store_lock_state(path: Path) -> _StoreLockState:
    key = Path(os.path.abspath(path.expanduser()))
    with _STORE_LOCK_STATES_GUARD:
        state = _STORE_LOCK_STATES.get(key)
        if state is None:
            state = _StoreLockState()
            _STORE_LOCK_STATES[key] = state
        return state


def default_plugins_root(*, home_dir: Path | None = None) -> Path:
    """Return the default user-level plugin storage directory (``~/.wisp/plugins``)."""

    base = home_dir if home_dir is not None else Path.home()
    return base.expanduser() / ".wisp" / PLUGINS_DIR_NAME


def write_all(fd: int, data: bytes) -> None:
    """Write every byte in ``data`` to file descriptor ``fd``."""

    view = memoryview(data)
    while view:
        written = os.write(fd, view)
        if written == 0:
            raise OSError("Plugin store write made no progress")
        view = view[written:]


def sync_directory(path: Path) -> None:
    """Flush directory metadata on POSIX platforms."""

    if os.name != "posix":
        return
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)
    fd = os.open(path, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def ensure_private_directory(path: Path) -> None:
    """Create ``path`` if needed and enforce private user-owned directory permissions."""

    missing: list[Path] = []
    current = path
    while not current.exists():
        if is_link_like(current):
            raise PluginSecurityError(f"Plugin directory path must not be a symlink: {current}")
        missing.append(current)
        parent = current.parent
        if parent == current:
            break
        current = parent

    for directory in reversed(missing):
        try:
            directory.mkdir(mode=PRIVATE_DIR_MODE)
        except FileExistsError:
            pass
        _validate_private_directory(directory)
    _validate_private_directory(path)


def _validate_private_directory(path: Path) -> None:
    try:
        info = path.lstat()
    except OSError as exc:
        raise PluginStoreError(f"Could not inspect plugin directory {path}: {exc}") from exc
    if is_link_like(path) or stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise PluginSecurityError(f"Plugin directory is not a real directory: {path}")
    if os.name != "posix":
        return
    getuid = getattr(os, "getuid", None)
    if getuid is not None and info.st_uid != getuid():
        raise PluginSecurityError(f"Plugin directory is not owned by the current user: {path}")
    if stat.S_IMODE(info.st_mode) & 0o077:
        path.chmod(PRIVATE_DIR_MODE)
        info = path.lstat()
        if stat.S_IMODE(info.st_mode) & 0o077:
            raise PluginSecurityError(f"Plugin directory is not private: {path}")


def validate_rev_token(rev: str) -> str:
    """Validate a materialized revision directory token (commit SHA or local digest)."""

    if (
        not isinstance(rev, str)
        or not _REV_TOKEN_PATTERN.fullmatch(rev)
        or ".." in rev
        or rev.endswith(".")
    ):
        raise PluginValidationError(f"Invalid plugin revision token: {rev!r}")
    return rev


class PluginStore:
    """Durable, locked, private storage under ``~/.wisp/plugins/``."""

    def __init__(self, root: Path | None = None, *, home_dir: Path | None = None) -> None:
        resolved = root if root is not None else default_plugins_root(home_dir=home_dir)
        self.root = resolved.expanduser().resolve(strict=False)

    @property
    def marketplaces_path(self) -> Path:
        return self.root / MARKETPLACES_FILENAME

    @property
    def installed_path(self) -> Path:
        return self.root / INSTALLED_FILENAME

    @property
    def project_approvals_path(self) -> Path:
        return self.root / PROJECT_APPROVALS_FILENAME

    @property
    def marketplaces_dir(self) -> Path:
        return self.root / MARKETPLACES_DIR_NAME

    @property
    def cache_dir(self) -> Path:
        return self.root / CACHE_DIR_NAME

    @property
    def data_dir(self) -> Path:
        return self.root / DATA_DIR_NAME

    @property
    def lock_path(self) -> Path:
        return self.root / STORE_LOCK_FILENAME

    @contextmanager
    def transaction_lock(self) -> Iterator[None]:
        """Serialize registry updates across threads and cooperating Wisp processes."""

        state = _store_lock_state(self.lock_path)
        with state.lock:
            with self._interprocess_lock():
                yield

    def load_marketplaces(self) -> MarketplacesRegistry:
        """Load ``marketplaces.json``, returning an empty registry if absent."""

        return self._load_registry(self.marketplaces_path, MarketplacesRegistry)

    def save_marketplaces(self, registry: MarketplacesRegistry) -> None:
        """Atomically persist ``marketplaces.json``.

        Callers performing read-modify-write sequences must hold
        :meth:`transaction_lock` (or use :meth:`update_marketplaces`).
        """

        self._save_registry(self.marketplaces_path, registry)

    def update_marketplaces(
        self,
        mutator: Callable[[MarketplacesRegistry], MarketplacesRegistry],
    ) -> MarketplacesRegistry:
        """Execute a locked read-modify-write update on ``marketplaces.json``."""

        return self._update_registry(self.marketplaces_path, MarketplacesRegistry, mutator)

    def load_installed_plugins(self) -> InstalledPluginsRegistry:
        """Load ``installed.json``, returning an empty registry if absent."""

        return self._load_registry(self.installed_path, InstalledPluginsRegistry)

    def save_installed_plugins(self, registry: InstalledPluginsRegistry) -> None:
        """Atomically persist ``installed.json``.

        Callers performing read-modify-write sequences must hold
        :meth:`transaction_lock` (or use :meth:`update_installed_plugins`).
        """

        self._save_registry(self.installed_path, registry)

    def update_installed_plugins(
        self,
        mutator: Callable[[InstalledPluginsRegistry], InstalledPluginsRegistry],
    ) -> InstalledPluginsRegistry:
        """Execute a locked read-modify-write update on ``installed.json``."""

        return self._update_registry(self.installed_path, InstalledPluginsRegistry, mutator)

    def load_project_approvals(self) -> ProjectPluginApprovalsRegistry:
        """Load ``project-approvals.json``, returning an empty registry if absent."""

        return self._load_registry(self.project_approvals_path, ProjectPluginApprovalsRegistry)

    def save_project_approvals(self, registry: ProjectPluginApprovalsRegistry) -> None:
        """Atomically persist ``project-approvals.json`` under :meth:`transaction_lock`."""

        self._save_registry(self.project_approvals_path, registry)

    def update_project_approvals(
        self,
        mutator: Callable[[ProjectPluginApprovalsRegistry], ProjectPluginApprovalsRegistry],
    ) -> ProjectPluginApprovalsRegistry:
        """Execute a locked read-modify-write update on ``project-approvals.json``."""

        return self._update_registry(
            self.project_approvals_path, ProjectPluginApprovalsRegistry, mutator
        )

    def _update_registry(
        self,
        path: Path,
        model_cls: type[_ModelT],
        mutator: Callable[[_ModelT], _ModelT],
    ) -> _ModelT:
        with self.transaction_lock():
            current = self._load_registry(path, model_cls)
            updated = mutator(current)
            self._save_registry(path, updated)
            return updated

    def marketplace_snapshot_dir(self, name: str, rev: str) -> Path:
        """Return the validated snapshot path ``marketplaces/<name>/<rev>``."""

        safe_name = validate_plugin_identifier(name, kind="marketplace")
        safe_rev = validate_rev_token(rev)
        return self.marketplaces_dir / safe_name / safe_rev

    def plugin_cache_dir(self, marketplace: str, plugin: str, rev: str) -> Path:
        """Return the validated cache path ``cache/<marketplace>/<plugin>/<rev>``."""

        safe_market = validate_plugin_identifier(marketplace, kind="marketplace")
        safe_plugin = validate_plugin_identifier(plugin, kind="plugin")
        safe_rev = validate_rev_token(rev)
        return self.cache_dir / safe_market / safe_plugin / safe_rev

    def plugin_data_dir(self, plugin: str, marketplace: str) -> Path:
        """Return the persistent plugin data path ``data/<plugin>@<marketplace>``."""

        safe_plugin = validate_plugin_identifier(plugin, kind="plugin")
        safe_market = validate_plugin_identifier(marketplace, kind="marketplace")
        return self.data_dir / f"{safe_plugin}@{safe_market}"

    def project_plugin_data_dir(self, project_root: Path, plugin: str, marketplace: str) -> Path:
        """Return a deterministic user-owned data directory for a project-local plugin."""

        safe_plugin = validate_plugin_identifier(plugin, kind="plugin")
        safe_market = validate_plugin_identifier(marketplace, kind="marketplace")
        project_key = project_root.expanduser().resolve(strict=False).as_posix()
        digest = hashlib.sha256(project_key.encode("utf-8")).hexdigest()[:16]
        return self.data_dir / "_projects" / digest / safe_market / safe_plugin

    def ensure_plugin_data_dir(self, plugin: str, marketplace: str) -> Path:
        """Create and validate ``data/<plugin>@<marketplace>`` with private permissions."""

        ensure_private_directory(self.root)
        ensure_private_directory(self.data_dir)
        target = self.plugin_data_dir(plugin, marketplace)
        ensure_private_directory(target)
        return target

    @contextmanager
    def _interprocess_lock(self) -> Iterator[None]:
        ensure_private_directory(self.root)
        lock_path = self.lock_path
        try:
            before = lock_path.lstat()
        except FileNotFoundError:
            before = None
        except OSError as exc:
            raise PluginStoreError(f"Could not inspect plugin lock {lock_path}: {exc}") from exc

        if before is not None:
            if is_link_like(lock_path) or not stat.S_ISREG(before.st_mode):
                raise PluginSecurityError(f"Plugin lock is not a regular file: {lock_path}")
            if before.st_nlink != 1:
                raise PluginSecurityError(f"Plugin lock has multiple hard links: {lock_path}")

        flags = os.O_CREAT | os.O_RDWR | getattr(os, "O_NOFOLLOW", 0)
        try:
            fd = os.open(lock_path, flags, PRIVATE_FILE_MODE)
        except OSError as exc:
            if exc.errno == errno.ELOOP:
                raise PluginSecurityError(f"Plugin lock is a symlink: {lock_path}") from exc
            raise PluginStoreError(f"Could not open plugin lock {lock_path}: {exc}") from exc
        unlock: Callable[[], object] | None = None
        try:
            try:
                info = os.fstat(fd)
                current = lock_path.lstat()
            except OSError as exc:
                raise PluginStoreError(f"Could not inspect plugin lock {lock_path}: {exc}") from exc
            if (
                not stat.S_ISREG(info.st_mode)
                or not stat.S_ISREG(current.st_mode)
                or info.st_nlink != 1
                or current.st_nlink != 1
                or (info.st_dev, info.st_ino) != (current.st_dev, current.st_ino)
                or (
                    before is not None
                    and (info.st_dev, info.st_ino) != (before.st_dev, before.st_ino)
                )
            ):
                raise PluginSecurityError(f"Plugin lock changed while being opened: {lock_path}")

            if os.name == "posix":
                os.fchmod(fd, PRIVATE_FILE_MODE)
                import fcntl

                try:
                    fcntl.flock(fd, fcntl.LOCK_EX)
                except OSError as exc:
                    raise PluginStoreError(
                        f"Could not lock plugin lock file {lock_path}: {exc}"
                    ) from exc
                unlock = partial(fcntl.flock, fd, fcntl.LOCK_UN)
            elif os.name == "nt":
                import msvcrt

                try:
                    if info.st_size == 0:
                        os.write(fd, b"\0")
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_LOCK, 1)  # type: ignore[attr-defined]
                except OSError as exc:
                    raise PluginStoreError(
                        f"Could not lock plugin lock file {lock_path}: {exc}"
                    ) from exc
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

    def _load_registry(self, path: Path, model_cls: type[_ModelT]) -> _ModelT:
        try:
            path_info = path.lstat()
        except FileNotFoundError:
            return model_cls()
        except OSError as exc:
            raise PluginStoreError(f"Could not inspect plugin registry {path}: {exc}") from exc

        if (
            is_link_like(path)
            or stat.S_ISLNK(path_info.st_mode)
            or not stat.S_ISREG(path_info.st_mode)
        ):
            raise PluginSecurityError(f"Plugin registry is not a regular file: {path}")
        if path_info.st_nlink != 1:
            raise PluginSecurityError(f"Plugin registry has multiple hard links: {path}")

        try:
            fd = os.open(path, _READ_FILE_FLAGS)
        except FileNotFoundError:
            return model_cls()
        except OSError as exc:
            raise PluginStoreError(f"Could not open plugin registry {path}: {exc}") from exc

        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise PluginSecurityError(f"Plugin registry changed to unsafe file: {path}")
            if info.st_size > MAX_REGISTRY_BYTES:
                raise PluginStoreError(
                    f"Plugin registry {path} exceeds maximum size ({MAX_REGISTRY_BYTES} bytes)"
                )
            chunks: list[bytes] = []
            remaining = MAX_REGISTRY_BYTES + 1
            while remaining > 0:
                chunk = os.read(fd, min(65536, remaining))
                if not chunk:
                    break
                chunks.append(chunk)
                remaining -= len(chunk)
            raw_bytes = b"".join(chunks)
            if len(raw_bytes) > MAX_REGISTRY_BYTES:
                raise PluginStoreError(
                    f"Plugin registry {path} exceeds maximum size ({MAX_REGISTRY_BYTES} bytes)"
                )
        finally:
            os.close(fd)

        try:
            payload = json.loads(raw_bytes.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise PluginStoreError(f"Corrupted JSON in plugin registry {path}: {exc}") from exc
        if not isinstance(payload, dict):
            raise PluginStoreError(f"Plugin registry {path} must contain a JSON object")
        try:
            return model_cls.model_validate(payload)
        except ValidationError as exc:
            raise PluginStoreError(f"Invalid plugin registry schema in {path}: {exc}") from exc

    def _save_registry(self, path: Path, model: BaseModel) -> None:
        ensure_private_directory(self.root)
        payload = model.model_dump(mode="json")
        data = (json.dumps(payload, indent=2, sort_keys=True) + "\n").encode("utf-8")
        if len(data) > MAX_REGISTRY_BYTES:
            raise PluginStoreError(
                f"Plugin registry {path} exceeds maximum size ({MAX_REGISTRY_BYTES} bytes)"
            )
        temp_path = path.with_name(f".{path.name}.{uuid4().hex}.tmp")
        flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY | getattr(os, "O_NOFOLLOW", 0)
        fd = -1
        signature: tuple[int, int] | None = None
        try:
            fd = os.open(temp_path, flags, PRIVATE_FILE_MODE)
            info = os.fstat(fd)
            signature = (info.st_dev, info.st_ino)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise PluginSecurityError(f"Plugin registry temp file is not private: {temp_path}")
            if os.name == "posix":
                os.fchmod(fd, PRIVATE_FILE_MODE)
            write_all(fd, data)
            os.fsync(fd)
            os.close(fd)
            fd = -1
            os.replace(temp_path, path)
            signature = None
            sync_directory(path.parent)
        except OSError as exc:
            raise PluginStoreError(f"Could not write plugin registry {path}: {exc}") from exc
        finally:
            if fd != -1:
                os.close(fd)
            if signature is not None:
                _unlink_if_same_file(temp_path, signature)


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
