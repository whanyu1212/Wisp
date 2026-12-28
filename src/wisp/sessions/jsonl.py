"""Append-only JSONL session persistence."""

from __future__ import annotations

import os
import re
import shutil
import stat
from collections.abc import Callable, Iterable, Iterator, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from copy import deepcopy
from dataclasses import dataclass, replace
from datetime import UTC, datetime
from pathlib import Path
from uuid import uuid4

import anyio

from wisp import events
from wisp.events import (
    ImagePart,
    JsonObject,
    WispEvent,
)
from wisp.messages import Message
from wisp.sessions.branching import (
    SessionBranchProjection,
    project_fork_from_user_message,
    project_session_path,
)
from wisp.sessions.catalog import SessionCatalogPage, read_catalog_page
from wisp.sessions.entries import (
    ActiveLeafSessionEntry,
    CompactionSessionEntry,
    EventSessionEntry,
    MessageSessionEntry,
    PersistedEventEnvelope,
    SessionEntry,
    SessionInfoSessionEntry,
    is_session_tree_entry,
    session_entry_from_json,
    session_entry_to_json,
    typed_event_from_envelope,
)
from wisp.sessions.errors import (
    AmbiguousSessionError,
    MalformedSessionEntryError,
    SessionError,
    SessionNavigationCancelledError,
    SessionNotFoundError,
    SessionUnrevertUnavailableError,
    StaleSessionTreeError,
    StaleSessionWriterError,
)
from wisp.sessions.file_io import (
    PRIVATE_FILE_MODE,
    FileSignature,
    ensure_private_directory,
    interprocess_lock,
    open_session_snapshot,
    prepare_session_file,
    recover_incomplete_tail,
    session_file_has_complete_tail,
    session_file_signature,
    session_file_state,
    sync_directory,
    sync_file,
    unlink_expected_file,
    unlink_if_same_file,
    write_all,
)
from wisp.sessions.images import IMAGE_DIRECTORY_NAME, SessionImageError, SessionImageStore
from wisp.sessions.pagination import (
    DEFAULT_SESSION_MESSAGE_PAGE_LIMIT,
    DEFAULT_SESSION_TREE_PAGE_LIMIT,
    MAX_SESSION_MESSAGE_PAGE_LIMIT,
    MAX_SESSION_TREE_PAGE_LIMIT,
    MessagePageIndex,
    SessionMessagePage,
    SessionTreeNodeSummary,
    SessionTreePage,
    SessionTreeView,
    message_page_from_index,
    message_page_index_from_entries,
    tree_page_from_entries,
    validate_message_page_limit,
)
from wisp.sessions.replay import (
    SessionReplay,
    SessionReplayError,
    SessionTreeState,
    StaleCompactionError,
    replay_session_entries,
    resolve_session_tree,
)
from wisp.sessions.summaries import read_session_summary_metadata

# Each session's scratch folder, beside the session files: scratch/<session_id>.
SCRATCH_DIRECTORY_NAME = "scratch"
# A session id names its scratch folder only when it is one plain path component.
# Wisp's own ids are hex; an id read from a session file is otherwise unchecked.
_SCRATCH_NAME_PATTERN = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}")
SAVED_SESSION_ID_PATTERN = r"^[0-9a-f]{32}$"
_SAVED_SESSION_ID = re.compile(SAVED_SESSION_ID_PATTERN)


_ACTIVE_SESSION_DELETE_ERROR = (
    "Cannot delete the active session; start a new session or select another session first"
)


class _UnconditionalAppend:
    """Sentinel distinguishing no concurrency check from an expected empty leaf."""


_UNCONDITIONAL_APPEND = _UnconditionalAppend()
_EXPECTED_APPEND_LEAF: ContextVar[str | None | _UnconditionalAppend] = ContextVar(
    "wisp_expected_append_leaf",
    default=_UNCONDITIONAL_APPEND,
)
_EXPECTED_COMPACTION_LEAF: ContextVar[str | None | _UnconditionalAppend] = ContextVar(
    "wisp_expected_compaction_leaf",
    default=_UNCONDITIONAL_APPEND,
)

__all__ = [
    "AmbiguousSessionError",
    "DEFAULT_SESSION_MESSAGE_PAGE_LIMIT",
    "DEFAULT_SESSION_TREE_PAGE_LIMIT",
    "JsonlSession",
    "JsonlSessionStore",
    "MAX_SESSION_MESSAGE_PAGE_LIMIT",
    "MAX_SESSION_TREE_PAGE_LIMIT",
    "SessionForkResult",
    "SessionDeletion",
    "SessionMessagePage",
    "SessionNameChange",
    "SessionRunSnapshot",
    "SessionStatsSnapshot",
    "SessionSummary",
    "SessionTreeNavigation",
    "SessionTreeNodeSummary",
    "SessionTreeUnrevert",
    "SessionTreePage",
    "SessionError",
    "SessionNotFoundError",
    "StaleCompactionError",
    "StaleSessionWriterError",
]


@dataclass(frozen=True, slots=True)
class SessionForkResult:
    """A forked session plus the selected user prompt and images to edit and resubmit."""

    session: JsonlSession
    source_session_id: str
    source_active_leaf_id: str | None
    source_session_name: str | None
    fork_leaf_id: str | None
    selected_entry_id: str
    selected_prompt: str
    selected_images: tuple[ImagePart, ...] = ()


@dataclass(frozen=True, slots=True)
class _ValidatedEntries:
    """One file read and the tree resolved while validating it."""

    entries: list[SessionEntry]
    tree: SessionTreeState


@dataclass(frozen=True, slots=True)
class SessionRunSnapshot:
    """One coherent provider context and durable position for starting a run."""

    entry_count: int
    active_leaf_id: str | None
    replay: SessionReplay
    name: str | None = None


@dataclass(frozen=True, slots=True)
class SessionStatsSnapshot:
    """Lifetime entries and active context from the same validated session revision."""

    entries: tuple[SessionEntry, ...]
    tree: SessionTreeState
    replay: SessionReplay


@dataclass(frozen=True, slots=True)
class SessionSummary:
    """Bounded metadata for listing persisted sessions without loading messages."""

    session_id: str
    path: Path
    updated_at: datetime
    entry_count: int
    active_leaf_id: str | None
    name: str | None = None


@dataclass(frozen=True, slots=True)
class SessionNameChange:
    """The durable result of appending one session display-name metadata record."""

    session_id: str
    path: Path
    previous_name: str | None
    name: str | None
    entry_count: int


@dataclass(frozen=True, slots=True)
class SessionDeletion:
    """The durable result of removing one saved session and its private scratch folder."""

    session_id: str
    path: Path
    scratch_removed: bool = False


@dataclass(frozen=True, slots=True)
class SessionTreeNavigation:
    """The durable result of navigating within one append-only session tree."""

    selected_entry_id: str
    previous_active_leaf_id: str | None
    active_leaf_id: str | None
    editor_text: str | None
    changed: bool
    entry_count: int
    # The selected user message's images, returned to the editor with its text.
    editor_images: tuple[ImagePart, ...] = ()


@dataclass(frozen=True, slots=True)
class SessionTreeUnrevert:
    """The durable result of reversing the latest explicit tree navigation."""

    source_transition_id: str
    previous_active_leaf_id: str | None
    active_leaf_id: str | None
    entry_count: int


class JsonlSessionStore:
    """Creates and opens JSONL-backed Wisp sessions."""

    def __init__(self, root: Path) -> None:
        self.root = root

    def create(self) -> JsonlSession:
        session_id = uuid4().hex
        timestamp = datetime.now(UTC).strftime("%Y%m%d-%H%M%S")
        path = self.root / f"{timestamp}-{session_id[:8]}.jsonl"
        return JsonlSession(session_id=session_id, path=path)

    async def clone(
        self,
        source: JsonlSession,
        *,
        expected_active_leaf_id: str | None,
    ) -> JsonlSession:
        """Copy the source's complete active branch into a new session."""

        return await anyio.to_thread.run_sync(
            self._clone_once,
            source,
            expected_active_leaf_id,
            None,
        )

    async def clone_to_leaf(
        self,
        source: JsonlSession,
        leaf_id: str,
        *,
        expected_active_leaf_id: str | None,
    ) -> JsonlSession:
        """Copy one explicit source root-to-leaf path into a new session."""

        return await anyio.to_thread.run_sync(
            self._clone_once,
            source,
            expected_active_leaf_id,
            leaf_id,
        )

    async def fork_from_user_message(
        self,
        source: JsonlSession,
        entry_id: str,
        *,
        expected_active_leaf_id: str | None,
    ) -> SessionForkResult:
        """Fork before one user message and return its editable prompt text."""

        return await anyio.to_thread.run_sync(
            self._fork_from_user_message_once,
            source,
            entry_id,
            expected_active_leaf_id,
        )

    def load(self, reference: str | Path) -> JsonlSession:
        """Open a session by JSONL path, filename, full id, or id prefix."""

        path = self._resolve_path(reference)
        return JsonlSession(session_id=_read_session_id(path), path=path)

    def saved_session_for_prompt(
        self,
        session_id: str,
        *,
        current: JsonlSession,
        check_cancelled: Callable[[], None] = lambda: None,
    ) -> SavedSessionReader:
        """Bind a full saved ID to one local active-path snapshot for a prompt.

        Args:
            session_id (str): The full ID the user chose to share.
            current (JsonlSession): The conversation receiving the prompt.
            check_cancelled (Callable): Raise to stop file lookup or parsing.

        Returns:
            SavedSessionReader: A reader pinned to the chosen session snapshot.

        Raises:
            ValueError: The selection is invalid, ambiguous, or unavailable.
        """

        if _SAVED_SESSION_ID.fullmatch(session_id) is None:
            raise ValueError("Sharing requires a full saved session ID")
        if current.session_id == session_id:
            raise ValueError("The current session cannot be shared as a past session")

        try:
            root = self.root.resolve()
            current_path = current.path.resolve()
            try:
                current_file = _file_identity(current_path.stat())
            except FileNotFoundError:
                current_file = None
            selected: tuple[Path, tuple[int, int]] | None = None
            for path in root.glob("*.jsonl"):
                check_cancelled()
                try:
                    info = path.lstat()
                    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                        continue
                    file_id = _file_identity(info)
                    entries, _ = _read_saved_entries(
                        path, file_id, check_cancelled=check_cancelled, limit=1
                    )
                except (OSError, SessionError):
                    continue  # An unreadable candidate cannot establish its saved ID.
                if not entries or entries[0].session_id != session_id:
                    continue
                if path == current_path or file_id == current_file:
                    raise ValueError("The current session cannot be shared as a past session")
                if selected is not None:
                    raise ValueError("The saved session ID matches more than one file")
                selected = path, file_id
        except OSError as exc:
            raise ValueError("Could not read the saved session store") from exc
        if selected is None:
            raise ValueError("The selected saved session is unavailable")
        path, file_id = selected
        try:
            entries, signature = _read_saved_entries(path, file_id, check_cancelled=check_cancelled)
            if not entries or entries[0].session_id != session_id:
                raise SessionError("The selected saved session changed")
            index = message_page_index_from_entries(entries, conversation_only=True)
        except (OSError, SessionError) as exc:
            raise ValueError(
                "The selected saved session or its active history is unavailable"
            ) from exc
        return SavedSessionReader(session_id, path, signature, index)

    def delete(
        self,
        session_id: str,
        *,
        active_session_id: str | None = None,
        active_session_path: Path | None = None,
    ) -> SessionDeletion:
        """Delete one inactive saved session and its private scratch folder.

        Acquires the session's in-process and interprocess file locks before
        unlinking the JSONL file, validates that scratch directories are regular
        user-owned folders rather than symlinks, and never deletes from the shared
        content-addressed ``images`` directory used across sessions and clones.

        Args:
            session_id (str): Exact saved session identifier to delete.
            active_session_id (str | None): Currently selected session ID, refused.
            active_session_path (Path | None): Currently selected session path, refused.

        Returns:
            SessionDeletion: The deleted session ID, file path, and whether scratch was removed.

        Raises:
            ValueError: ``session_id`` is not a safe plain identifier.
            SessionNotFoundError: No saved session matches ``session_id`` exactly.
            AmbiguousSessionError: Multiple saved session files share ``session_id``.
            SessionError: ``session_id`` names the active session, a symlink/unsafe path
                blocked deletion, or removing the file/scratch directory failed.
        """

        if _SCRATCH_NAME_PATTERN.fullmatch(session_id) is None:
            raise ValueError(f"Invalid session ID: {session_id!r}")
        if active_session_id is not None and session_id == active_session_id:
            raise SessionError(_ACTIVE_SESSION_DELETE_ERROR)
        target_path, file_id = self._find_session_file_by_exact_id(session_id)
        if active_session_path is not None and _same_session_path(
            target_path, file_id, active_session_path
        ):
            raise SessionError(_ACTIVE_SESSION_DELETE_ERROR)
        scratch_dir = _validate_scratch_for_deletion(self.root, session_id)
        state = session_file_state(target_path)
        try:
            with state.lock:
                with interprocess_lock(target_path, prepare_parent=True):
                    current_info = _inspect_session_file_for_deletion(
                        target_path, session_id, file_id
                    )
                    entries, _ = _read_saved_entries(
                        target_path,
                        _file_identity(current_info),
                        check_cancelled=lambda: None,
                        limit=1,
                    )
                    if not entries or entries[0].session_id != session_id:
                        raise SessionError(f"Session file changed before deletion: {target_path}")
                    unlink_expected_file(target_path, file_id)
                    state.generation += 1
                    sync_directory(target_path.parent)
        except OSError as exc:
            raise SessionError(f"Could not delete session file: {target_path}") from exc

        scratch_removed = False
        if scratch_dir is not None:
            validated_scratch = _validate_scratch_for_deletion(self.root, session_id)
            if validated_scratch is not None:
                try:
                    shutil.rmtree(validated_scratch)
                    sync_directory(validated_scratch.parent)
                except OSError as exc:
                    raise SessionError(
                        f"Deleted session file {target_path}, but could not remove scratch "
                        f"directory {validated_scratch}"
                    ) from exc
                scratch_removed = True

        return SessionDeletion(
            session_id=session_id,
            path=target_path.resolve(strict=False),
            scratch_removed=scratch_removed,
        )

    def _find_session_file_by_exact_id(self, session_id: str) -> tuple[Path, tuple[int, int]]:
        try:
            root_info = self.root.lstat()
        except FileNotFoundError as exc:
            raise SessionNotFoundError(f"Session not found: {session_id}") from exc
        except OSError as exc:
            raise SessionError(f"Could not inspect session directory: {self.root}") from exc
        if stat.S_ISLNK(root_info.st_mode) or not stat.S_ISDIR(root_info.st_mode):
            raise SessionError(f"Session directory is not a directory: {self.root}")

        matches: list[tuple[Path, tuple[int, int]]] = []
        for path in sorted(self.root.glob("*.jsonl"), key=lambda candidate: candidate.name):
            try:
                info = path.lstat()
                if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                    continue
                file_id = _file_identity(info)
                entries, _ = _read_saved_entries(
                    path,
                    file_id,
                    check_cancelled=lambda: None,
                    limit=1,
                )
            except (OSError, SessionError):
                continue
            if entries and entries[0].session_id == session_id:
                matches.append((path, file_id))

        if not matches:
            raise SessionNotFoundError(f"Session not found: {session_id}")
        if len(matches) > 1:
            raise AmbiguousSessionError(f"Session ID matches more than one file: {session_id}")
        return matches[0]

    def latest(self) -> JsonlSession:
        """Open the newest session file in the store."""

        files = list(self._session_files())
        if not files:
            raise SessionNotFoundError(f"No sessions found in {self.root}")
        path = max(files, key=lambda candidate: (candidate.stat().st_mtime_ns, candidate.name))
        return JsonlSession(session_id=_read_session_id(path), path=path)

    def summaries(self, limit: int | None = None) -> tuple[SessionSummary, ...]:
        """Return newest-first metadata for persisted sessions."""

        if limit is not None and limit < 0:
            raise ValueError("limit must be non-negative")
        files = tuple(
            sorted(
                self._session_files(),
                key=lambda candidate: (candidate.stat().st_mtime_ns, candidate.name),
                reverse=True,
            )
        )
        selected = files[:limit] if limit is not None else files
        return tuple(self._summary_for_path(path) for path in selected)

    def catalog_page(
        self,
        *,
        limit: int = 50,
        query: str = "",
        cursor: str | None = None,
        check_cancelled: Callable[[], None] = lambda: None,
        read_only: bool = False,
    ) -> SessionCatalogPage:
        """Search current session names and IDs using bounded, stable pages.

        Args:
            limit (int): Maximum summaries, from zero through 200.
            query (str): Case-insensitive literal name or ID substring.
            cursor (str | None): Opaque continuation from an earlier result.
            check_cancelled (Callable): Raise to stop scanning cancelled work.
            read_only (bool): Leave session files and lock sidecars untouched.

        Returns:
            SessionCatalogPage: Results with opaque forward/backward cursors.

        Raises:
            ValueError: Query or limit bounds are invalid.
            SessionError: Metadata is invalid or the catalog cursor is stale.
        """
        return read_catalog_page(
            files=(lambda: self._read_only_session_files(check_cancelled))
            if read_only
            else self._session_files,
            summary=lambda path: self._summary_for_path(
                path, check_cancelled=check_cancelled, read_only=read_only
            ),
            limit=limit,
            query=query,
            cursor=cursor,
            check_cancelled=check_cancelled,
        )

    def _clone_once(
        self,
        source: JsonlSession,
        expected_active_leaf_id: str | None,
        leaf_id: str | None,
    ) -> JsonlSession:
        entries, active_leaf_id = source._snapshot_entries_for_branch_once(  # noqa: SLF001
            expected_active_leaf_id
        )
        selected_leaf_id = active_leaf_id if leaf_id is None else leaf_id
        if selected_leaf_id is None:
            raise SessionError("Cannot clone an empty session")
        projection = project_session_path(entries, leaf_id=selected_leaf_id)
        return self._persist_projection(
            projection, source=source, name=_session_name_from_entries(entries)
        )

    def _fork_from_user_message_once(
        self,
        source: JsonlSession,
        entry_id: str,
        expected_active_leaf_id: str | None,
    ) -> SessionForkResult:
        entries, source_active_leaf_id = source._snapshot_entries_for_branch_once(  # noqa: SLF001
            expected_active_leaf_id
        )
        projection = project_fork_from_user_message(entries, entry_id=entry_id)
        target = self._persist_projection(projection, source=source, name=None)
        assert projection.selected_entry_id is not None
        assert projection.selected_prompt is not None
        return SessionForkResult(
            session=target,
            source_session_id=source.session_id,
            source_active_leaf_id=source_active_leaf_id,
            source_session_name=_session_name_from_entries(entries),
            fork_leaf_id=projection.source_leaf_id,
            selected_entry_id=projection.selected_entry_id,
            selected_prompt=projection.selected_prompt,
            selected_images=projection.selected_images,
        )

    def _persist_projection(
        self,
        projection: SessionBranchProjection,
        *,
        source: JsonlSession,
        name: str | None,
    ) -> JsonlSession:
        target = self.create()
        # A session opened by path from outside this store has its own image
        # directory; copy what the projected entries and a fork's selected message
        # reference so they resolve here. Storing is idempotent and replaces a
        # damaged copy already in the target.
        if source.images.directory != target.images.directory:
            for image in (*_referenced_images(projection.entries), *projection.selected_images):
                target.images.store(source.images.read(image))
        if not projection.entries and name is None:
            return target
        copied_tree_entries = tuple(
            entry.model_copy(update={"session_id": target.session_id})
            for entry in projection.entries
        )
        copied_entries: tuple[SessionEntry, ...] = copied_tree_entries
        if name is not None:
            copied_entries = (
                *copied_entries,
                SessionInfoSessionEntry(session_id=target.session_id, name=name),
            )
        target._create_with_entries_once(copied_entries)  # noqa: SLF001
        return target

    def _summary_for_path(
        self,
        path: Path,
        *,
        check_cancelled: Callable[[], None] | None = None,
        read_only: bool = False,
    ) -> SessionSummary:
        info = path.stat()
        metadata = read_session_summary_metadata(
            path, check_cancelled=check_cancelled, read_only=read_only
        )
        return SessionSummary(
            session_id=metadata.session_id,
            path=path if read_only else path.resolve(strict=False),
            updated_at=datetime.fromtimestamp(info.st_mtime, UTC),
            entry_count=metadata.entry_count,
            active_leaf_id=metadata.active_leaf_id,
            name=metadata.name,
        )

    def _resolve_path(self, reference: str | Path) -> Path:
        selected = Path(reference).expanduser()
        direct_candidates = [selected]
        if not selected.is_absolute():
            direct_candidates.append(self.root / selected)
        for candidate in direct_candidates:
            try:
                info = candidate.lstat()
            except FileNotFoundError:
                continue
            except OSError as exc:
                raise SessionError(f"Could not inspect session file: {candidate}") from exc
            if stat.S_ISLNK(info.st_mode):
                raise SessionError(f"Session file is not a regular file: {candidate}")
            if stat.S_ISREG(info.st_mode):
                return candidate.resolve(strict=False)

        ref_text = str(reference)
        matches = [path for path in self._session_files() if _matches_reference(path, ref_text)]
        if not matches:
            raise SessionNotFoundError(f"Session not found: {reference}")
        if len(matches) > 1:
            matched = ", ".join(path.name for path in matches[:5])
            suffix = "..." if len(matches) > 5 else ""
            raise AmbiguousSessionError(
                f"Session reference is ambiguous: {reference} ({matched}{suffix})"
            )
        return matches[0]

    def _session_files(self) -> tuple[Path, ...]:
        if not self.root.exists():
            return ()
        files = (path for path in self.root.glob("*.jsonl") if prepare_session_file(path))
        return tuple(sorted(files, key=lambda path: path.name))

    def _read_only_session_files(self, check_cancelled: Callable[[], None]) -> tuple[Path, ...]:
        files: list[Path] = []
        for path in self.root.resolve().glob("*.jsonl"):
            check_cancelled()
            try:
                info = path.lstat()
                if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size == 0:
                    continue
                with open_session_snapshot(
                    path, expected_identity=_file_identity(info), allow_append=True
                ) as (
                    _,
                    lines,
                ):
                    committed = next(lines, None) is not None
            except FileNotFoundError:
                continue
            if committed:
                files.append(path)
        return tuple(sorted(files, key=lambda path: path.name))


@dataclass(frozen=True, slots=True)
class SavedSessionReader:
    """Read pages from the single physical file selected for a prompt."""

    session_id: str
    path: Path
    signature: FileSignature
    index: MessagePageIndex

    def read_message_page(
        self, *, limit: int, before_entry_id: str | None = None
    ) -> SessionMessagePage:
        """Project only user and assistant text on the selected session's active path."""

        info = self.path.lstat()
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_nlink != 1
            or session_file_signature(info) != self.signature
        ):
            raise SessionError("The selected saved session changed")
        return message_page_from_index(
            self.index,
            session_id=self.session_id,
            path=self.path,
            limit=limit,
            before_entry_id=before_entry_id,
            after_entry_id=None,
            conversation_only=True,
        )


def _read_saved_entries(
    path: Path,
    file_id: tuple[int, int],
    *,
    check_cancelled: Callable[[], None],
    limit: int | None = None,
) -> tuple[list[SessionEntry], FileSignature]:
    try:
        with open_session_snapshot(
            path, expected_identity=file_id, check_cancelled=check_cancelled
        ) as (signature, lines):
            return (
                _parse_session_entries(
                    (line.decode("utf-8") for line in lines), path, limit=limit
                ).entries,
                signature,
            )
    except UnicodeDecodeError as exc:
        raise SessionError("The selected saved session is invalid") from exc


def _file_identity(info: os.stat_result) -> tuple[int, int]:
    return info.st_dev, info.st_ino


def _regular_file_identity(path: Path) -> tuple[int, int] | None:
    try:
        info = path.lstat()
    except OSError:
        return None
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        return None
    return _file_identity(info)


def _same_session_path(
    target_path: Path,
    target_file_id: tuple[int, int],
    active_path: Path,
) -> bool:
    if target_path.resolve(strict=False) == active_path.expanduser().resolve(strict=False):
        return True
    active_identity = _regular_file_identity(active_path)
    return active_identity is not None and active_identity == target_file_id


def _inspect_session_file_for_deletion(
    target_path: Path,
    session_id: str,
    expected_file_id: tuple[int, int],
) -> os.stat_result:
    try:
        info = target_path.lstat()
    except FileNotFoundError as exc:
        raise SessionNotFoundError(f"Session not found: {session_id}") from exc
    except OSError as exc:
        raise SessionError(
            f"Could not inspect session file before deletion: {target_path}"
        ) from exc
    if (
        stat.S_ISLNK(info.st_mode)
        or not stat.S_ISREG(info.st_mode)
        or info.st_nlink != 1
        or _file_identity(info) != expected_file_id
    ):
        raise SessionError(f"Session file changed before deletion: {target_path}")
    return info


def _validate_existing_private_directory(path: Path, *, label: str) -> os.stat_result | None:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise SessionError(f"Could not inspect {label}: {path}") from exc
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise SessionError(f"{label} is not a directory: {path}")
    if os.name == "posix":
        getuid = getattr(os, "getuid", None)
        if getuid is not None and info.st_uid != getuid():
            raise SessionError(f"{label} is not owned by the current user: {path}")
    return info


def _validate_scratch_for_deletion(root: Path, session_id: str) -> Path | None:
    scratch_root = root / SCRATCH_DIRECTORY_NAME
    if (
        _validate_existing_private_directory(scratch_root, label="Session scratch directory")
        is None
    ):
        return None
    scratch_dir = scratch_root / session_id
    if _validate_existing_private_directory(scratch_dir, label="Session scratch directory") is None:
        return None
    return scratch_dir


class JsonlSession:
    """A single append-only JSONL session file."""

    def __init__(self, *, session_id: str, path: Path) -> None:
        self.session_id = session_id
        self.path = path
        self._append_lock = anyio.Lock()
        self._file_state = session_file_state(path)
        self._entry_index: dict[str, SessionEntry] | None = None
        self._entry_index_generation: int | None = None
        self._entry_index_signature: FileSignature | None = None
        self._message_page_index: MessagePageIndex | None = None
        self._run_snapshot: SessionRunSnapshot | None = None
        self._session_tree: SessionTreeState | None = None
        self.images = SessionImageStore(path.parent / IMAGE_DIRECTORY_NAME)

    async def store_image(self, data: bytes) -> ImagePart:
        """Validate an image and make it durable before a message references it.

        Args:
            data (bytes): The complete image file.

        Returns:
            ImagePart: The reference to attach to a user message.

        Raises:
            ImageRejectedError: The bytes fail Wisp's image checks.
            SessionError: The image could not be written.
        """

        return await anyio.to_thread.run_sync(self.images.store, data)

    async def read_image(self, image: ImagePart) -> bytes:
        """Return the stored bytes of an image a message references.

        Args:
            image (ImagePart): A reference recorded on one of this session's messages.

        Returns:
            bytes: Exactly the bytes that were stored.

        Raises:
            SessionImageError: The image is missing or no longer matches its digest.
        """

        return await anyio.to_thread.run_sync(self.images.read, image)

    async def ensure_scratch_directory(self) -> Path:
        """Create this session's private scratch folder if missing, and return it.

        The folder sits beside the session files, at ``scratch/<session_id>``, so a
        resumed session finds the files it wrote before and its prompt names the same
        folder in every process. Like the session folder, it is owner-only.

        Returns:
            Path: The resolved folder.

        Raises:
            SessionError: The session id is not a plain folder name, or the folder
                or ``scratch`` above it is not a private directory owned by the
                current user.
            OSError: The folder could not be created.
        """

        # An id from a session file could otherwise be absolute or climb out with
        # "..", and the folder would open somewhere else to the file tools.
        if _SCRATCH_NAME_PATTERN.fullmatch(self.session_id) is None:
            raise SessionError(f"Session id cannot name a scratch folder: {self.session_id!r}")
        scratch = self.path.parent / SCRATCH_DIRECTORY_NAME
        directory = scratch / self.session_id

        def ensure() -> Path:
            # Checking `scratch` too keeps a link planted there from moving the folder.
            ensure_private_directory(scratch)
            ensure_private_directory(directory)
            return directory.resolve()

        return await anyio.to_thread.run_sync(ensure)

    async def append_message(
        self,
        message: Message,
        *,
        operation_id: str | None = None,
    ) -> SessionEntry:
        entry = MessageSessionEntry(
            session_id=self.session_id,
            message=message,
            operation_id=operation_id,
        )
        expected_active_leaf_id = _EXPECTED_APPEND_LEAF.get()
        if isinstance(expected_active_leaf_id, _UnconditionalAppend):
            return await self.append_entry(entry)
        return await self.append_entry_if_current(
            entry,
            expected_active_leaf_id=expected_active_leaf_id,
        )

    async def append_message_if_current(
        self,
        message: Message,
        *,
        expected_active_leaf_id: str | None,
        operation_id: str | None = None,
    ) -> SessionEntry:
        """Append a message through the public seam while enforcing run ownership."""

        token = _EXPECTED_APPEND_LEAF.set(expected_active_leaf_id)
        try:
            return await self.append_message(message, operation_id=operation_id)
        finally:
            _EXPECTED_APPEND_LEAF.reset(token)

    async def append_event(
        self,
        event: WispEvent,
        *,
        operation_id: str | None = None,
    ) -> SessionEntry:
        """Persist a structured runtime event for audit/debugging."""

        entry = EventSessionEntry(
            session_id=self.session_id,
            event=PersistedEventEnvelope(payload=event.model_dump(mode="json")),
            operation_id=operation_id,
        )
        return await self.append_entry(entry)

    async def set_name(
        self,
        name: str,
        *,
        operation_id: str | None = None,
        cancel_requested: Callable[[], bool] | None = None,
    ) -> SessionNameChange:
        """Append a session display-name metadata record."""

        entry = SessionInfoSessionEntry(
            session_id=self.session_id,
            name=name,
            operation_id=operation_id,
        )
        async with self._append_lock:
            change = await anyio.to_thread.run_sync(
                self._set_name_once,
                entry,
                cancel_requested,
            )
            assert change is not None
            return change

    async def set_initial_name(self, name: str) -> SessionNameChange | None:
        """Save a generated title only if the session still exists and was never named.

        Args:
            name (str): Suggested display name.

        Returns:
            SessionNameChange | None: The change, or None for a busy, replaced,
            deleted, previously named or explicitly cleared session.
        """
        entry = SessionInfoSessionEntry(session_id=self.session_id, name=name)
        if self._append_lock.locked():
            return None
        return await anyio.to_thread.run_sync(self._set_name_once, entry, None, True)

    async def append_entry(self, entry: SessionEntry) -> SessionEntry:
        """Persist a prebuilt entry once, keyed by its stable entry id."""

        if entry.session_id != self.session_id:
            raise SessionError(
                f"Session entry belongs to {entry.session_id}, not {self.session_id}"
            )
        async with self._append_lock:
            return await anyio.to_thread.run_sync(
                self._append_entry_once,
                entry,
                _EXPECTED_APPEND_LEAF.get(),
            )

    async def append_entry_if_current(
        self,
        entry: SessionEntry,
        *,
        expected_active_leaf_id: str | None,
    ) -> SessionEntry:
        """Persist an entry only against the active leaf observed by its run."""

        token = _EXPECTED_APPEND_LEAF.set(expected_active_leaf_id)
        try:
            return await self.append_entry(entry)
        finally:
            _EXPECTED_APPEND_LEAF.reset(token)

    async def append_compaction_entry(
        self,
        entry: SessionEntry,
        *,
        expected_context_entry_ids: Sequence[str],
    ) -> SessionEntry:
        """Atomically append a compaction if its planned context is still active."""

        if entry.session_id != self.session_id:
            raise SessionError(
                f"Session entry belongs to {entry.session_id}, not {self.session_id}"
            )
        if not isinstance(entry, CompactionSessionEntry):
            raise SessionError("Atomic compaction append requires a compaction entry")
        expected = tuple(expected_context_entry_ids)
        async with self._append_lock:
            return await anyio.to_thread.run_sync(
                self._append_compaction_entry_once,
                entry,
                expected,
                _EXPECTED_COMPACTION_LEAF.get(),
            )

    async def append_compaction_entry_if_current(
        self,
        entry: SessionEntry,
        *,
        expected_context_entry_ids: Sequence[str],
        expected_active_leaf_id: str | None,
    ) -> SessionEntry:
        """Append a compaction only against the active leaf observed by its run."""

        token = _EXPECTED_COMPACTION_LEAF.set(expected_active_leaf_id)
        try:
            return await self.append_compaction_entry(
                entry,
                expected_context_entry_ids=expected_context_entry_ids,
            )
        finally:
            _EXPECTED_COMPACTION_LEAF.reset(token)

    async def select_active_leaf(
        self,
        active_leaf_id: str | None,
        *,
        expected_active_leaf_id: str | None,
        operation_id: str | None = None,
    ) -> ActiveLeafSessionEntry:
        """Atomically select an existing tree node through append-only state."""

        entry = ActiveLeafSessionEntry(
            session_id=self.session_id,
            previous_leaf_id=expected_active_leaf_id,
            active_leaf_id=active_leaf_id,
            operation_id=operation_id,
        )
        persisted = await self.append_entry(entry)
        assert isinstance(persisted, ActiveLeafSessionEntry)
        return persisted

    async def navigate_tree(
        self,
        entry_id: str,
        *,
        expected_active_leaf_id: str | None,
        operation_id: str | None = None,
        cancel_requested: Callable[[], bool] | None = None,
    ) -> SessionTreeNavigation:
        """Atomically navigate to one stored entry using Pi-style prompt restoration."""

        if not entry_id:
            raise ValueError("Session tree entry id must be non-empty")
        async with self._append_lock:
            return await anyio.to_thread.run_sync(
                self._navigate_tree_once,
                entry_id,
                expected_active_leaf_id,
                operation_id,
                cancel_requested,
            )

    async def unrevert_tree(
        self,
        *,
        expected_active_leaf_id: str | None,
        operation_id: str | None = None,
        cancel_requested: Callable[[], bool] | None = None,
    ) -> SessionTreeUnrevert:
        """Reverse the latest eligible explicit navigation through append-only state."""

        async with self._append_lock:
            return await anyio.to_thread.run_sync(
                self._unrevert_tree_once,
                expected_active_leaf_id,
                operation_id,
                cancel_requested,
            )

    async def truncate_entries(self, count: int) -> None:
        """Remove entries after count, preserving the first count entries."""

        if count < 0:
            raise ValueError("Session entry count cannot be negative")
        async with self._append_lock:
            await anyio.to_thread.run_sync(self._truncate_entries_once, count)

    async def truncate_operation_entries(self, count: int, *, operation_id: str) -> bool:
        """Truncate an owned suffix only if no other writer appended within it."""

        if count < 0:
            raise ValueError("Session entry count cannot be negative")
        async with self._append_lock:
            return await anyio.to_thread.run_sync(
                self._truncate_operation_entries_once,
                count,
                operation_id,
            )

    async def restore_active_leaf_for_operation(
        self,
        count: int,
        active_leaf_id: str | None,
        *,
        operation_id: str,
    ) -> bool:
        """Restore a run's starting leaf if it owns all subsequent tree changes."""

        if count < 0:
            raise ValueError("Session entry count cannot be negative")
        async with self._append_lock:
            return await anyio.to_thread.run_sync(
                self._restore_active_leaf_for_operation_once,
                count,
                active_leaf_id,
                operation_id,
            )

    def read_entries(self) -> tuple[SessionEntry, ...]:
        """Read all committed entries, repairing an incomplete final record first.

        Served from the validated entry index so repeated reads of one session
        parse the file once. Resuming a long session previously re-parsed it for
        every derived read (context replay, name, entry count), which dominated
        startup: three full passes over a 10 MB transcript before the first
        frame. The index refreshes itself whenever the file's signature or
        generation changes, so callers still observe external writes.
        """

        return self.read_entry_snapshot()

    def read_run_snapshot(self) -> SessionRunSnapshot:
        """Read provider context and its active leaf under one session lock."""

        with self._locked_run_snapshot(require_exists=False) as snapshot:
            return snapshot

    def read_existing_run_snapshot(self) -> SessionRunSnapshot:
        """Read provider context for an existing session without modifying its directory."""

        with self._locked_run_snapshot(require_exists=True) as snapshot:
            return snapshot

    def read_stats_snapshot(self) -> SessionStatsSnapshot:
        """Capture the complete audit alongside the cached tree and replay.

        Treat entries and their nested data as read-only because the index shares
        them with other readers. As in a run snapshot, the caller owns its copy
        of the replay's mutable codemode state.

        Returns:
            SessionStatsSnapshot: A consistent view for accounting after releasing the locks.

        Raises:
            SessionNotFoundError: The saved session no longer exists.
        """
        with self._locked_run_snapshot(require_exists=True) as snapshot:
            assert self._entry_index is not None and self._session_tree is not None
            return SessionStatsSnapshot(
                entries=tuple(self._entry_index.values()),
                tree=self._session_tree,
                replay=snapshot.replay,
            )

    @contextmanager
    def _locked_run_snapshot(self, *, require_exists: bool) -> Iterator[SessionRunSnapshot]:
        with self._file_state.lock:
            with self._interprocess_lock(prepare_parent=not require_exists):
                if require_exists and self._validate_session_file() is None:
                    raise SessionNotFoundError(f"Session file does not exist: {self.path}")
                self._refresh_entry_index()
                if self._run_snapshot is None:
                    assert self._entry_index is not None
                    entries = tuple(self._entry_index.values())
                    if self._session_tree is None:
                        self._session_tree = resolve_session_tree(entries)
                    replay = replay_session_entries(entries, tree=self._session_tree)
                    self._run_snapshot = SessionRunSnapshot(
                        entry_count=len(entries),
                        active_leaf_id=replay.active_leaf_id,
                        replay=replay,
                        name=_session_name_from_entries(entries),
                    )
                yield replace(
                    self._run_snapshot,
                    replay=replace(
                        self._run_snapshot.replay,
                        codemode_state=deepcopy(self._run_snapshot.replay.codemode_state),
                    ),
                )

    def read_entry_snapshot(self) -> tuple[SessionEntry, ...]:
        """Read an append-ordered snapshot through the validated entry index."""

        with self._file_state.lock:
            with self._interprocess_lock(prepare_parent=False):
                if self._validate_session_file() is None:
                    raise SessionNotFoundError(f"Session file does not exist: {self.path}")
                self._refresh_entry_index()
                assert self._entry_index is not None
                return tuple(self._entry_index.values())

    def read_messages(self) -> tuple[Message, ...]:
        """Read all persisted messages from the session file."""

        return tuple(
            entry.message for entry in self.read_entries() if isinstance(entry, MessageSessionEntry)
        )

    def read_name(self) -> str | None:
        """Read the latest append-only display name for this session."""

        if not self.path.is_file():
            return None
        return _session_name_from_entries(self.read_entries())

    def read_context(self) -> SessionReplay:
        """Replay the active provider context while preserving durable entry ids."""

        return replay_session_entries(self.read_entries())

    def read_active_leaf_id(self) -> str | None:
        """Read the append-only selected leaf for subsequent replay and appends."""

        return resolve_session_tree(self.read_entries()).active_leaf_id

    def read_active_path(self) -> tuple[SessionEntry, ...]:
        """Read the selected root-to-leaf tree path, excluding state records."""

        return tuple(resolve_session_tree(self.read_entries()).active_path)

    def read_message_page(
        self,
        *,
        limit: int = DEFAULT_SESSION_MESSAGE_PAGE_LIMIT,
        before_entry_id: str | None = None,
        after_entry_id: str | None = None,
        entry_ids: tuple[str, ...] = (),
        complete_structure: bool = False,
        full_content: bool = False,
    ) -> SessionMessagePage:
        """Read an active-path transcript page in chronological order.

        Complete-structure readers receive the original text and tool arguments;
        pagination bounds the number of messages without discarding their content.

        Args:
            limit (int): Maximum number of messages in this page.
            before_entry_id (str | None): Exclusive cursor for an older page.
            after_entry_id (str | None): Exclusive cursor for a newer page.
            entry_ids (tuple[str, ...]): Exact active-path entries to retrieve instead
                of a cursor-based page.
            complete_structure (bool): Preserve all tool calls, text, and arguments.
            full_content (bool): Retrieve one exact entry without preview limits.

        Returns:
            SessionMessagePage: Chronological messages and continuation cursors.

        Raises:
            ValueError: Pagination bounds or selectors are invalid.
            SessionError: The session or requested active-path entry cannot be read.
        """

        validate_message_page_limit(limit)
        with self._file_state.lock:
            with self._interprocess_lock(prepare_parent=False):
                if self._validate_session_file() is None:
                    raise SessionNotFoundError(f"Session file does not exist: {self.path}")
                self._refresh_entry_index()
                if self._message_page_index is None:
                    assert self._entry_index is not None
                    entries = tuple(self._entry_index.values())
                    if self._session_tree is None:
                        self._session_tree = resolve_session_tree(entries)
                    self._message_page_index = message_page_index_from_entries(
                        entries,
                        tree=self._session_tree,
                        session_name=_session_name_from_entries(entries),
                    )
                return message_page_from_index(
                    self._message_page_index,
                    session_id=self.session_id,
                    path=self.path,
                    limit=limit,
                    before_entry_id=before_entry_id,
                    after_entry_id=after_entry_id,
                    entry_ids=entry_ids,
                    complete_structure=complete_structure,
                    full_content=full_content,
                )

    def read_tree_page(
        self,
        *,
        limit: int = DEFAULT_SESSION_TREE_PAGE_LIMIT,
        after_entry_id: str | None = None,
        view: SessionTreeView = "tree",
    ) -> SessionTreePage:
        """Read append-order tree nodes or newest-first prompts on the active path.

        Args:
            limit (int): Maximum number of nodes in this page.
            after_entry_id (str | None): Exclusive cursor in the selected view's order.
            view (SessionTreeView): All tree nodes or active-path user prompts.

        Returns:
            SessionTreePage: Bounded metadata and counts for the selected view.

        Raises:
            ValueError: The limit or cursor is invalid.
            SessionError: The session cannot be read or the cursor is absent from the view.
        """

        try:
            self.path.lstat()
        except FileNotFoundError:
            entries: tuple[SessionEntry, ...] = ()
        else:
            entries = self.read_entries()
        return tree_page_from_entries(
            entries,
            session_id=self.session_id,
            path=self.path,
            limit=limit,
            after_entry_id=after_entry_id,
            view=view,
        )

    def read_context_messages(self) -> tuple[Message, ...]:
        """Read only the messages in the active replay context."""

        return self.read_context().messages

    def read_events(self) -> tuple[JsonObject, ...]:
        """Read all persisted structured events from the session file."""

        return tuple(
            entry.event.payload
            for entry in self.read_entries()
            if isinstance(entry, EventSessionEntry)
        )

    def read_typed_events(self) -> tuple[events.KnownWispEvent, ...]:
        """Validate retained raw events through the supported event schemas."""

        return tuple(
            typed_event_from_envelope(
                entry.event,
                source=f"{self.path} entry {entry.id}",
            )
            for entry in self.read_entries()
            if isinstance(entry, EventSessionEntry)
        )

    def _snapshot_entries_for_branch_once(
        self,
        expected_active_leaf_id: str | None,
    ) -> tuple[tuple[SessionEntry, ...], str | None]:
        """Read one coherent tree snapshot and reject stale branch requests."""

        with self._file_state.lock:
            with self._interprocess_lock(prepare_parent=False):
                self._refresh_entry_index()
                assert self._entry_index is not None
                entries = tuple(self._entry_index.values())
                active_leaf_id = _active_leaf_id(self._entry_index)
                if active_leaf_id != expected_active_leaf_id:
                    raise StaleSessionTreeError(
                        "Session tree changed: expected active leaf "
                        f"{expected_active_leaf_id!r}, found {active_leaf_id!r}"
                    )
                resolve_session_tree(entries)
                return entries, active_leaf_id

    def _create_with_entries_once(self, entries: tuple[SessionEntry, ...]) -> None:
        """Exclusively publish a complete projected session file."""

        with self._file_state.lock:
            with self._interprocess_lock():
                self._create_with_entries_locked(entries)

    def _create_with_entries_locked(self, entries: tuple[SessionEntry, ...]) -> None:
        """Publish projected entries while holding the destination mutation locks."""

        if not entries:
            raise ValueError("Projected session entries cannot be empty")
        if any(entry.session_id != self.session_id for entry in entries):
            raise SessionError("Projected entries do not belong to the target session")
        # Validate both the tree and provider-visible compaction semantics before
        # making the target path discoverable.
        replay_session_entries(entries)
        self._require_stored_images(entries)
        lines = tuple(session_entry_to_json(entry) for entry in entries)

        ensure_private_directory(self.path.parent)
        flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY
        if hasattr(os, "O_NOFOLLOW"):
            flags |= os.O_NOFOLLOW
        temp_path = self.path.with_name(f".{self.path.name}.{uuid4().hex}.tmp")
        fd = -1
        created_signature: tuple[int, int] | None = None
        published = False
        try:
            fd = os.open(temp_path, flags, PRIVATE_FILE_MODE)
            info = os.fstat(fd)
            created_signature = (info.st_dev, info.st_ino)
            if not stat.S_ISREG(info.st_mode):
                raise SessionError(f"Session file is not a regular file: {temp_path}")
            if os.name == "posix":
                os.fchmod(fd, PRIVATE_FILE_MODE)
            with os.fdopen(fd, "w", encoding="utf-8") as session_file:
                fd = -1
                for line in lines:
                    session_file.write(line)
                    session_file.write("\n")

            persisted = tuple(_read_entries_unlocked(temp_path).entries)
            if persisted != entries:
                raise SessionError(f"Projected session validation failed: {temp_path}")
            # A hard link publishes the already complete inode without replacing
            # any destination another process may have created concurrently.
            os.link(temp_path, self.path)
            published = True
            temp_path.unlink()
        except Exception:
            if fd != -1:
                os.close(fd)
            if created_signature is not None:
                unlink_if_same_file(temp_path, created_signature)
                if published:
                    unlink_if_same_file(self.path, created_signature)
            raise

        self._file_state.generation += 1
        self._entry_index = {entry.id: entry for entry in entries}
        self._entry_index_generation = self._file_state.generation
        final_info = self._validate_session_file()
        if final_info is None:
            self._invalidate_entry_index()
            raise SessionError(f"Projected session disappeared after creation: {self.path}")
        if created_signature != (final_info.st_dev, final_info.st_ino):
            self._invalidate_entry_index()
            raise SessionError(f"Projected session was replaced during creation: {self.path}")
        self._entry_index_signature = session_file_signature(final_info)

    def _append_line(self, line: str, *, preserve_activity: bool = False) -> None:
        """Append and sync one newline-committed record, rolling back on failure."""

        ensure_private_directory(self.path.parent)
        data = f"{line}\n".encode()
        existed = self._validate_session_file() is not None
        flags = os.O_APPEND | os.O_WRONLY
        if not preserve_activity:
            flags |= os.O_CREAT
        if hasattr(os, "O_NOFOLLOW"):
            flags |= os.O_NOFOLLOW
        fd = os.open(self.path, flags, PRIVATE_FILE_MODE)
        try:
            info = os.fstat(fd)
        except Exception:
            os.close(fd)
            raise
        signature = (info.st_dev, info.st_ino)
        original_size = info.st_size
        if preserve_activity and session_file_signature(info) != self._entry_index_signature:
            os.close(fd)
            raise StaleSessionWriterError(f"Session changed before naming: {self.path}")

        def sync_append() -> None:
            if preserve_activity:
                # --continue and the catalog use mtime, including after a rollback.
                os.utime(
                    fd if os.utime in os.supports_fd else self.path,
                    ns=(info.st_atime_ns, info.st_mtime_ns),
                )
            sync_file(fd)

        try:
            if not stat.S_ISREG(info.st_mode):
                raise SessionError(f"Session file is not a regular file: {self.path}")
            if os.name == "posix":
                os.fchmod(fd, PRIVATE_FILE_MODE)
            write_all(fd, data)
            sync_append()
            if not existed:
                sync_directory(self.path.parent)
        except Exception as append_error:
            try:
                os.ftruncate(fd, original_size)
                sync_append()
            except OSError as rollback_error:
                raise SessionError(
                    "Session append failed and rollback could not be synchronized for "
                    f"{self.path}: append error: {append_error}"
                ) from rollback_error
            finally:
                os.close(fd)
            if not existed and original_size == 0:
                unlink_if_same_file(self.path, signature)
                sync_directory(self.path.parent)
            raise
        else:
            os.close(fd)

    def _append_entry_once(
        self,
        entry: SessionEntry,
        expected_active_leaf_id: str | None | _UnconditionalAppend,
    ) -> SessionEntry:
        with self._file_state.lock:
            with self._interprocess_lock():
                return self._append_entry_locked(
                    entry,
                    expected_active_leaf_id=expected_active_leaf_id,
                )

    def _append_compaction_entry_once(
        self,
        entry: SessionEntry,
        expected_context_entry_ids: tuple[str, ...],
        expected_active_leaf_id: str | None | _UnconditionalAppend,
    ) -> SessionEntry:
        with self._file_state.lock:
            with self._interprocess_lock():
                self._refresh_entry_index()
                existing = self._persisted_entry_locked(entry)
                if existing is not None:
                    return existing
                assert self._entry_index is not None
                entries = tuple(self._entry_index.values())
                replay = replay_session_entries(entries)
                if replay.context_entry_ids != expected_context_entry_ids:
                    raise StaleCompactionError(
                        "Compaction plan is stale: expected context entry ids "
                        f"{expected_context_entry_ids}, found {replay.context_entry_ids}"
                    )
                return self._append_entry_locked(
                    entry,
                    expected_active_leaf_id=expected_active_leaf_id,
                )

    def _set_name_once(
        self,
        entry: SessionInfoSessionEntry,
        cancel_requested: Callable[[], bool] | None,
        initial_only: bool = False,
    ) -> SessionNameChange | None:
        if not self._file_state.lock.acquire(blocking=not initial_only):
            return None
        try:
            with interprocess_lock(self.path, blocking=not initial_only):
                if initial_only:
                    # A delayed suggestion must never repair or recreate a file.
                    info = self._validate_session_file()
                    if (
                        info is None
                        or self._entry_index_signature is None
                        or (info.st_dev, info.st_ino) != self._entry_index_signature[:2]
                        or not session_file_has_complete_tail(self.path)
                    ):
                        return None
                self._refresh_entry_index()
                assert self._entry_index is not None
                # A clear is a durable decision too. Check it under the same file
                # lock as the append, including writes by other Wisp processes.
                if initial_only and (
                    not self._entry_index
                    or next(iter(self._entry_index.values())).session_id != self.session_id
                    or any(
                        isinstance(row, SessionInfoSessionEntry)
                        for row in self._entry_index.values()
                    )
                ):
                    return None
                previous_name = _session_name_from_entries(tuple(self._entry_index.values()))
                _raise_if_session_name_cancelled(cancel_requested)
                persisted = self._append_entry_locked(entry, preserve_activity=initial_only)
                assert isinstance(persisted, SessionInfoSessionEntry)
                return SessionNameChange(
                    session_id=self.session_id,
                    path=self.path,
                    previous_name=previous_name,
                    name=persisted.name,
                    entry_count=len(self._entry_index),
                )
        except BlockingIOError:
            if initial_only:
                return None
            raise
        finally:
            self._file_state.lock.release()

    def _navigate_tree_once(
        self,
        entry_id: str,
        expected_active_leaf_id: str | None,
        operation_id: str | None,
        cancel_requested: Callable[[], bool] | None,
    ) -> SessionTreeNavigation:
        with self._file_state.lock:
            with self._interprocess_lock():
                self._refresh_entry_index()
                assert self._entry_index is not None
                entries = tuple(self._entry_index.values())
                tree = resolve_session_tree(entries)
                previous_active_leaf_id = tree.active_leaf_id
                if previous_active_leaf_id != expected_active_leaf_id:
                    raise StaleSessionTreeError(
                        "Session tree changed: expected active leaf "
                        f"{expected_active_leaf_id!r}, found {previous_active_leaf_id!r}"
                    )

                target = next((node for node in tree.nodes if node.id == entry_id), None)
                if target is None:
                    raise SessionReplayError(f"Session tree entry not found: {entry_id}")
                if entry_id == previous_active_leaf_id:
                    _raise_if_navigation_cancelled(cancel_requested)
                    return SessionTreeNavigation(
                        selected_entry_id=entry_id,
                        previous_active_leaf_id=previous_active_leaf_id,
                        active_leaf_id=previous_active_leaf_id,
                        editor_text=None,
                        changed=False,
                        entry_count=len(entries),
                    )

                editor_text: str | None = None
                editor_images: tuple[ImagePart, ...] = ()
                active_leaf_id: str | None = entry_id
                if isinstance(target, MessageSessionEntry) and target.message.role == "user":
                    active_leaf_id = target.parent_id
                    editor_text = target.message.prompt_content
                    editor_images = target.message.images or ()

                if active_leaf_id == previous_active_leaf_id:
                    _raise_if_navigation_cancelled(cancel_requested)
                    return SessionTreeNavigation(
                        selected_entry_id=entry_id,
                        previous_active_leaf_id=previous_active_leaf_id,
                        active_leaf_id=active_leaf_id,
                        editor_text=editor_text,
                        changed=False,
                        entry_count=len(entries),
                        editor_images=editor_images,
                    )

                selection = ActiveLeafSessionEntry(
                    session_id=self.session_id,
                    previous_leaf_id=previous_active_leaf_id,
                    active_leaf_id=active_leaf_id,
                    operation_id=operation_id,
                    reason="navigation",
                    selected_entry_id=entry_id,
                )
                replay_session_entries((*entries, selection))
                _raise_if_navigation_cancelled(cancel_requested)
                persisted = self._append_entry_locked(selection)
                assert isinstance(persisted, ActiveLeafSessionEntry)
                return SessionTreeNavigation(
                    selected_entry_id=entry_id,
                    previous_active_leaf_id=previous_active_leaf_id,
                    active_leaf_id=active_leaf_id,
                    editor_text=editor_text,
                    changed=True,
                    entry_count=len(self._entry_index),
                    editor_images=editor_images,
                )

    def _unrevert_tree_once(
        self,
        expected_active_leaf_id: str | None,
        operation_id: str | None,
        cancel_requested: Callable[[], bool] | None,
    ) -> SessionTreeUnrevert:
        with self._file_state.lock:
            with self._interprocess_lock():
                self._refresh_entry_index()
                assert self._entry_index is not None
                entries = tuple(self._entry_index.values())
                tree = resolve_session_tree(entries)
                if tree.active_leaf_id != expected_active_leaf_id:
                    raise StaleSessionTreeError(
                        "Session tree changed: expected active leaf "
                        f"{expected_active_leaf_id!r}, found {tree.active_leaf_id!r}"
                    )

                latest_change = next(
                    (
                        entry
                        for entry in reversed(entries)
                        if not isinstance(entry, SessionInfoSessionEntry)
                    ),
                    None,
                )
                if not isinstance(latest_change, ActiveLeafSessionEntry) or (
                    latest_change.reason != "navigation"
                ):
                    raise SessionUnrevertUnavailableError(
                        "No explicit session-tree navigation is available to unrevert"
                    )
                if latest_change.active_leaf_id != tree.active_leaf_id:
                    raise SessionUnrevertUnavailableError(
                        "The latest session-tree navigation is no longer active"
                    )

                selection = ActiveLeafSessionEntry(
                    session_id=self.session_id,
                    previous_leaf_id=tree.active_leaf_id,
                    active_leaf_id=latest_change.previous_leaf_id,
                    operation_id=operation_id,
                    reason="unrevert",
                    source_transition_id=latest_change.id,
                )
                replay_session_entries((*entries, selection))
                _raise_if_navigation_cancelled(cancel_requested)
                persisted = self._append_entry_locked(selection)
                assert isinstance(persisted, ActiveLeafSessionEntry)
                return SessionTreeUnrevert(
                    source_transition_id=latest_change.id,
                    previous_active_leaf_id=tree.active_leaf_id,
                    active_leaf_id=persisted.active_leaf_id,
                    entry_count=len(self._entry_index),
                )

    def _append_entry_locked(
        self,
        entry: SessionEntry,
        *,
        expected_active_leaf_id: str | None | _UnconditionalAppend = _UNCONDITIONAL_APPEND,
        preserve_activity: bool = False,
    ) -> SessionEntry:
        ensure_private_directory(self.path.parent)
        self._refresh_entry_index()
        existing = self._persisted_entry_locked(entry)
        if existing is not None:
            return existing

        assert self._entry_index is not None
        active_leaf_id = _active_leaf_id(self._entry_index)
        if (
            not isinstance(expected_active_leaf_id, _UnconditionalAppend)
            and active_leaf_id != expected_active_leaf_id
        ):
            raise StaleSessionWriterError(
                f"Session {self.session_id} changed before operation "
                f"{entry.operation_id!r} could append: expected active leaf "
                f"{expected_active_leaf_id!r}, found {active_leaf_id!r}"
            )
        if (
            is_session_tree_entry(entry)
            and entry.parent_id is not None
            and entry.parent_id != active_leaf_id
        ):
            if isinstance(expected_active_leaf_id, _UnconditionalAppend):
                raise SessionError(
                    f"Session entry {entry.id} specifies parent {entry.parent_id!r}, "
                    f"but the active leaf is {active_leaf_id!r}"
                )
            raise StaleSessionWriterError(
                f"Session {self.session_id} changed before operation "
                f"{entry.operation_id!r} could append: expected active leaf "
                f"{entry.parent_id!r}, found {active_leaf_id!r}"
            )
        persisted = (
            entry.model_copy(update={"parent_id": active_leaf_id})
            if is_session_tree_entry(entry)
            else entry
        )
        _validate_append_transition(
            persisted,
            entry_index=self._entry_index,
            active_leaf_id=active_leaf_id,
        )
        if isinstance(persisted, CompactionSessionEntry):
            replay_session_entries((*self._entry_index.values(), persisted))
        self._require_stored_images((persisted,))

        try:
            line = session_entry_to_json(persisted)
            if preserve_activity:
                self._append_line(line, preserve_activity=True)
            else:
                self._append_line(line)
            info = self._validate_session_file()
            if info is None:
                raise SessionError(f"Session file disappeared after append: {self.path}")
        except Exception:
            self._file_state.generation += 1
            self._invalidate_entry_index()
            raise
        self._file_state.generation += 1
        # Index what a later read of the file returns, not the in-memory object:
        # fields excluded from serialization (such as a message's transient
        # `prompt_cache_boundary`) must not survive only in this cache, or
        # branch projections would no longer match their own re-read copy.
        self._entry_index[persisted.id] = _as_persisted(persisted)
        self._entry_index_generation = self._file_state.generation
        self._entry_index_signature = session_file_signature(info)
        self._invalidate_derived_indexes()
        return persisted

    def _require_stored_images(self, entries: Sequence[SessionEntry]) -> None:
        """Refuse to persist a reference to an image that is not stored yet."""

        for image in _referenced_images(entries):
            if not self.images.contains(image):
                raise SessionImageError(
                    f"Session {self.session_id} cannot reference image {image.sha256}: "
                    f"it is not stored in {self.images.directory}"
                )

    def _persisted_entry_locked(self, entry: SessionEntry) -> SessionEntry | None:
        assert self._entry_index is not None
        existing = self._entry_index.get(entry.id)
        if existing is None:
            return None
        # The index holds entries as persisted; compare the retry the same way.
        candidate = _as_persisted(entry)
        if existing == candidate or _matches_detached_entry(existing, candidate):
            return existing
        raise SessionError(f"Session entry id conflicts with persisted data: {entry.id}")

    def _refresh_entry_index(self) -> None:
        info = self._validate_session_file()
        if (
            info is not None
            and self._entry_index is not None
            and self._entry_index_generation == self._file_state.generation
            and self._entry_index_signature == session_file_signature(info)
        ):
            return

        self._recover_incomplete_tail_locked()
        info = self._validate_session_file()
        if info is None:
            self._entry_index = {}
            self._entry_index_generation = self._file_state.generation
            self._entry_index_signature = None
            self._invalidate_derived_indexes()
            return

        signature = session_file_signature(info)
        if (
            self._entry_index is None
            or self._entry_index_generation != self._file_state.generation
            or self._entry_index_signature != signature
        ):
            index, tree = self._load_entry_index()
            self._invalidate_derived_indexes()
            self._entry_index = index
            self._entry_index_generation = self._file_state.generation
            self._entry_index_signature = signature
            self._session_tree = tree

    def _invalidate_entry_index(self) -> None:
        self._entry_index = None
        self._entry_index_generation = None
        self._entry_index_signature = None
        self._invalidate_derived_indexes()

    def _invalidate_derived_indexes(self) -> None:
        self._message_page_index = None
        self._run_snapshot = None
        self._session_tree = None

    def _load_entry_index(self) -> tuple[dict[str, SessionEntry], SessionTreeState]:
        validated = _read_entries_unlocked(self.path)
        # The decoder already checks uniqueness and reports the original line.
        return {entry.id: entry for entry in validated.entries}, validated.tree

    def _validate_session_file(self) -> os.stat_result | None:
        try:
            info = self.path.lstat()
        except FileNotFoundError:
            return None
        except OSError as exc:
            raise SessionError(f"Could not inspect session file: {self.path}") from exc
        if stat.S_ISLNK(info.st_mode) or not stat.S_ISREG(info.st_mode):
            raise SessionError(f"Session file is not a regular file: {self.path}")
        return info

    def _truncate_entries_once(self, count: int) -> None:
        with self._file_state.lock:
            with self._interprocess_lock():
                try:
                    self._truncate_entries(count)
                finally:
                    self._file_state.generation += 1
                    self._invalidate_entry_index()

    def _truncate_operation_entries_once(self, count: int, operation_id: str) -> bool:
        with self._file_state.lock:
            with self._interprocess_lock():
                if not self.path.is_file():
                    return False
                self._recover_incomplete_tail_locked()
                if not self.path.is_file():
                    return False
                entries = tuple(_read_entries_unlocked(self.path).entries)
                suffix = entries[count:]
                if not suffix or any(entry.operation_id != operation_id for entry in suffix):
                    return False
                try:
                    self._truncate_entries(count)
                finally:
                    self._file_state.generation += 1
                    self._invalidate_entry_index()
                return True

    def _restore_active_leaf_for_operation_once(
        self,
        count: int,
        active_leaf_id: str | None,
        operation_id: str,
    ) -> bool:
        with self._file_state.lock:
            with self._interprocess_lock():
                if not self.path.is_file():
                    return False
                self._refresh_entry_index()
                assert self._entry_index is not None
                entries = tuple(self._entry_index.values())
                # A concurrent name change remains in the log and cannot move the leaf.
                changes = [
                    row for row in entries[count:] if not isinstance(row, SessionInfoSessionEntry)
                ]
                if not changes or any(row.operation_id != operation_id for row in changes):
                    return False
                tree = resolve_session_tree(entries)
                if active_leaf_id is not None and all(
                    entry.id != active_leaf_id for entry in tree.nodes
                ):
                    return False
                if tree.active_leaf_id == active_leaf_id:
                    return True
                self._append_entry_locked(
                    ActiveLeafSessionEntry(
                        session_id=self.session_id,
                        operation_id=operation_id,
                        previous_leaf_id=tree.active_leaf_id,
                        active_leaf_id=active_leaf_id,
                    )
                )
                return True

    def _recover_incomplete_tail_locked(self) -> None:
        if recover_incomplete_tail(self.path):
            self._file_state.generation += 1
            self._invalidate_entry_index()

    @contextmanager
    def _interprocess_lock(self, *, prepare_parent: bool = True) -> Iterator[None]:
        """Serialize session access across cooperating Wisp processes."""

        with interprocess_lock(self.path, prepare_parent=prepare_parent):
            yield

    def _truncate_entries(self, count: int) -> None:
        if not self.path.is_file():
            return
        self._recover_incomplete_tail_locked()
        if not self.path.is_file():
            return
        entries = tuple(_read_entries_unlocked(self.path).entries)[:count]
        if not entries:
            info = self._validate_session_file()
            if info is not None:
                unlink_expected_file(self.path, (info.st_dev, info.st_ino))
                sync_directory(self.path.parent)
            return
        self._replace_lines([session_entry_to_json(entry) for entry in entries])

    def _replace_lines(self, lines: list[str]) -> None:
        """Atomically publish a complete replacement for the live session file."""

        ensure_private_directory(self.path.parent)
        data = "".join(f"{line}\n" for line in lines).encode()
        temp_path = self.path.with_name(f".{self.path.name}.{uuid4().hex}.tmp")
        flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY
        if hasattr(os, "O_NOFOLLOW"):
            flags |= os.O_NOFOLLOW
        fd = -1
        signature: tuple[int, int] | None = None
        try:
            fd = os.open(temp_path, flags, PRIVATE_FILE_MODE)
            info = os.fstat(fd)
            signature = (info.st_dev, info.st_ino)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise SessionError(f"Session temporary file is not regular: {temp_path}")
            if os.name == "posix":
                os.fchmod(fd, PRIVATE_FILE_MODE)
            write_all(fd, data)
            sync_file(fd)
            os.close(fd)
            fd = -1
            # Validate the staged JSONL before replacing the last committed file.
            _read_entries_unlocked(temp_path)
            os.replace(temp_path, self.path)
            signature = None
            sync_directory(self.path.parent)
        finally:
            if fd != -1:
                os.close(fd)
            if signature is not None:
                unlink_if_same_file(temp_path, signature)


def _active_leaf_id(entry_index: dict[str, SessionEntry]) -> str | None:
    """Read current leaf state from the last validated transition in constant time."""

    for entry in reversed(entry_index.values()):
        if is_session_tree_entry(entry):
            return entry.id
        if isinstance(entry, ActiveLeafSessionEntry):
            return entry.active_leaf_id
    return None


def _referenced_images(entries: Sequence[SessionEntry]) -> tuple[ImagePart, ...]:
    return tuple(
        image
        for entry in entries
        if isinstance(entry, MessageSessionEntry)
        for image in entry.message.images or ()
    )


def _session_name_from_entries(entries: Sequence[SessionEntry]) -> str | None:
    name: str | None = None
    for entry in entries:
        if isinstance(entry, SessionInfoSessionEntry):
            name = entry.name
    return name


def _raise_if_navigation_cancelled(
    cancel_requested: Callable[[], bool] | None,
) -> None:
    if cancel_requested is not None and cancel_requested():
        raise SessionNavigationCancelledError("Session tree navigation cancelled")


def _raise_if_session_name_cancelled(
    cancel_requested: Callable[[], bool] | None,
) -> None:
    if cancel_requested is not None and cancel_requested():
        raise SessionNavigationCancelledError("Session name update cancelled")


def _validate_append_transition(
    entry: SessionEntry,
    *,
    entry_index: dict[str, SessionEntry],
    active_leaf_id: str | None,
) -> None:
    """Validate one proposed transition against an already validated entry index."""

    if is_session_tree_entry(entry):
        if entry.parent_id != active_leaf_id:
            raise SessionReplayError(
                f"Session entry {entry.id} has parent {entry.parent_id!r}, "
                f"expected active leaf {active_leaf_id!r}"
            )
        return
    if isinstance(entry, SessionInfoSessionEntry):
        return

    assert isinstance(entry, ActiveLeafSessionEntry)
    resolve_session_tree((*entry_index.values(), entry))


def _matches_detached_entry(existing: SessionEntry, candidate: SessionEntry) -> bool:
    """Compare retry payloads while ignoring the parent assigned during persistence."""

    if not is_session_tree_entry(existing) or not is_session_tree_entry(candidate):
        return False
    if candidate.parent_id is not None:
        return False
    return candidate.model_copy(update={"parent_id": existing.parent_id}) == existing


def _matches_reference(path: Path, reference: str) -> bool:
    if path.name == reference or path.stem == reference:
        return True
    if path.name.startswith(reference) or path.stem.startswith(reference):
        return True
    try:
        session_id = _read_session_id(path)
    except SessionError:
        return False
    return session_id.startswith(reference)


def _as_persisted(entry: SessionEntry) -> SessionEntry:
    """Return ``entry`` as it reads back from disk, dropping serialization-excluded fields."""

    if isinstance(entry, MessageSessionEntry) and (
        entry.message.prompt_cache_boundary
        or entry.message.turn_scoped_instructions
        or entry.message.image_bytes is not None
    ):
        return entry.model_copy(
            update={
                "message": entry.message.model_copy(
                    update={
                        "prompt_cache_boundary": False,
                        "turn_scoped_instructions": False,
                        "image_bytes": None,
                    }
                )
            }
        )
    return entry


def _read_session_id(path: Path) -> str:
    for entry in _read_entries(path, limit=1):
        return entry.session_id
    raise SessionError(f"Session file is empty: {path}")


def _read_entries(path: Path, *, limit: int | None = None) -> list[SessionEntry]:
    state = session_file_state(path)
    with state.lock:
        with interprocess_lock(path, prepare_parent=False):
            if recover_incomplete_tail(path):
                state.generation += 1
            return _read_entries_unlocked(path, limit=limit).entries


def _read_entries_unlocked(path: Path, *, limit: int | None = None) -> _ValidatedEntries:
    if not path.is_file():
        raise SessionNotFoundError(f"Session file does not exist: {path}")

    try:
        with path.open("r", encoding="utf-8") as session_file:
            return _parse_session_entries(session_file, path, limit=limit)
    except UnicodeDecodeError as exc:
        raise SessionError(f"Session file is not valid UTF-8: {path}") from exc
    except OSError as exc:
        raise SessionError(f"Could not read session file: {path}") from exc


def _parse_session_entries(
    lines: Iterable[str], path: Path, *, limit: int | None
) -> _ValidatedEntries:
    entries = decode_session_entries(lines, path, limit=limit)
    return _ValidatedEntries(entries, resolve_session_tree(entries))


def decode_session_entries(
    lines: Iterable[str], path: Path, *, limit: int | None = None
) -> list[SessionEntry]:
    """Decode records with unique entry IDs and one session ID before tree replay.

    Args:
        lines (Iterable[str]): UTF-8 decoded JSONL records.
        path (Path): Source used in diagnostics.
        limit (int | None): Stop after this many entries when supplied.

    Returns:
        list[SessionEntry]: Strictly decoded entries in storage order.

    Raises:
        SessionError: A persisted record or its identity is invalid.
    """

    entries: list[SessionEntry] = []
    session_id: str | None = None
    seen_entry_ids: set[str] = set()
    path_text = str(path)
    for line_number, line in enumerate(lines, start=1):
        if line.isspace() or not line:
            continue
        source = f"{path_text}:{line_number}"
        entry = session_entry_from_json(line, source=source)
        if session_id is None:
            session_id = entry.session_id
        elif entry.session_id != session_id:
            raise MalformedSessionEntryError(
                f"Session entry at {source} belongs to {entry.session_id}, expected {session_id}"
            )
        if entry.id in seen_entry_ids:
            raise MalformedSessionEntryError(f"Duplicate session entry id {entry.id} at {source}")
        seen_entry_ids.add(entry.id)
        entries.append(entry)
        if limit is not None and len(entries) >= limit:
            break
    return entries
