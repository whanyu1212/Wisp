"""Shared policy, scan admission, and publication for project files and Git review."""

from __future__ import annotations

import json
from _thread import LockType
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field, replace
from pathlib import Path
from threading import Event, Lock

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.events import (
    ProjectFilesInvalidated,
    RpcGitDiffEdit,
    RpcGitDiffReported,
    RpcProjectFile,
    RpcProjectFilesReported,
)
from wisp.project_files import (
    MAX_PROJECT_FILES_REPORT_BYTES,
    FileIndexConfig,
    ProjectDirectory,
    ProjectScanCancelled,
    ProjectScanTimedOut,
    ProjectSnapshot,
    collect_project_directory,
    collect_project_snapshot,
)
from wisp.rpc.commands import GetGitDiffCommand, GetProjectFilesCommand
from wisp.rpc.coordinator import _RpcCommandCompleted, _RpcControlEvent, _RpcRunningCommand
from wisp.rpc.handlers.git_diff import collect_git_diff, session_edits
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter
from wisp.sessions import JsonlSession
from wisp.tools.context import ToolContext

ProjectFilesPublisher = TypeAliasType(
    "ProjectFilesPublisher",
    Callable[[RpcProjectFilesReported | RpcGitDiffReported, anyio.CancelScope], Awaitable[bool]],
)
_CATALOG_TIMEOUT_SECONDS = 30
# Pydantic v2 serializes `RpcProjectFile` without whitespace as
# `{"path":<json>,"kind":"file"}` (23 fixed bytes) or
# `{"path":<json>,"kind":"directory"}` (28 fixed bytes).
_PROJECT_FILE_FRAME_OVERHEAD = len(b'{"path":,"kind":"file"}')
_PROJECT_DIR_FRAME_OVERHEAD = len(b'{"path":,"kind":"directory"}')


def _json_string_utf8_len(value: str) -> int:
    """Return the exact UTF-8 byte length of ``value`` when JSON-encoded."""

    if value.isascii() and '"' not in value and "\\" not in value:
        return len(value) + 2
    return len(json.dumps(value, ensure_ascii=False).encode("utf-8"))


def _encoded_project_file_bytes(entry: RpcProjectFile) -> int:
    """Return the exact UTF-8 JSON byte length of ``entry.model_dump_json()``."""

    overhead = (
        _PROJECT_DIR_FRAME_OVERHEAD if entry.kind == "directory" else _PROJECT_FILE_FRAME_OVERHEAD
    )
    return overhead + _json_string_utf8_len(entry.path)


def project_files_report(
    snapshot: ProjectSnapshot,
    *,
    command_id: str,
    generation: int,
    directory: str | None = None,
    in_progress: bool = False,
    max_bytes: int = MAX_PROJECT_FILES_REPORT_BYTES,
) -> RpcProjectFilesReported:
    """Retain a sorted prefix within the complete encoded event's byte budget.

    Args:
        snapshot (ProjectSnapshot): Safe metadata sorted with parents before children.
        command_id (str): The requesting command's correlation ID.
        generation (int): Policy generation captured before scanning.
        directory (str | None): The requested directory, or None for the full catalog.
        in_progress (bool): The full catalog scan is still running.
        max_bytes (int): Maximum encoded report size, including a JSONL newline.

    Returns:
        RpcProjectFilesReported: Bounded metadata with truncation made explicit.

    Raises:
        ValueError: Even an empty event exceeds the supplied budget.
    """

    report = RpcProjectFilesReported(
        command_id=command_id,
        generation=generation,
        entries=(),
        truncated=snapshot.truncated,
        directory=directory,
        in_progress=in_progress,
    )
    size = len(report.model_dump_json().encode("utf-8")) + 1
    if size > max_bytes:
        raise ValueError("Project file report budget is too small")
    entries: list[RpcProjectFile] = []
    truncated = snapshot.truncated
    for entry in snapshot.entries:
        projected = RpcProjectFile(
            path=entry.path, kind="directory" if isinstance(entry, ProjectDirectory) else "file"
        )
        additional = _encoded_project_file_bytes(projected) + bool(entries)
        if size + additional > max_bytes:
            truncated = True
            break
        entries.append(projected)
        size += additional
    return report.model_copy(update={"entries": tuple(entries), "truncated": truncated})


@dataclass
class _ScanSlot:
    request_scope: anyio.CancelScope | None = None
    # Owned by the physical worker: abandoning a blocked syscall cannot admit
    # another scan before the first worker actually exits.
    worker_lock: LockType = field(default_factory=Lock)


class RpcProjectFiles:
    """One host's discovery policy and bounded directory, catalog, and Git reads."""

    def __init__(self, context: ToolContext) -> None:
        self.generation = 1
        self._context = context
        self._reserved_paths = context.protected_paths
        self._ready = anyio.Event()
        self._ready.set()
        self._directory_scan = _ScanSlot()
        self._catalog_scan = _ScanSlot()
        self._git_diff = _ScanSlot()

    def begin_policy_transition(self) -> ProjectFilesInvalidated:
        """Invalidate under the host's publication lock before configuration awaits.

        Returns:
            ProjectFilesInvalidated: Notification to publish before applying new policy.
        """

        self.generation += 1
        self._ready = anyio.Event()
        for slot in (self._directory_scan, self._catalog_scan, self._git_diff):
            if slot.request_scope is not None:
                slot.request_scope.cancel()
        return ProjectFilesInvalidated(generation=self.generation)

    def reserve_protected_paths(self, paths: tuple[str, ...]) -> None:
        """Keep candidate secrets protected even if runtime adoption later fails.

        Args:
            paths (tuple[str, ...]): Backend-resolved protection patterns to retain.
        """

        self._reserved_paths = tuple(dict.fromkeys((*self._reserved_paths, *paths)))

    def settle_policy(self, context: ToolContext) -> None:
        """Resume waiters with settled policy plus every protection already learned.

        Args:
            context (ToolContext): Active policy after successful or failed adoption.
        """

        self.reserve_protected_paths(context.protected_paths)
        self._context = replace(context, protected_paths=self._reserved_paths)
        self._ready.set()

    def is_current(self, generation: int) -> bool:
        """Check again under the host's publication lock, after any output wait.

        Args:
            generation (int): Policy generation captured by the scan.

        Returns:
            bool: Whether the scan still belongs to the settled policy.
        """

        return self._ready.is_set() and generation == self.generation

    def start(
        self,
        command: GetProjectFilesCommand | GetGitDiffCommand,
        *,
        task_group: TaskGroup,
        send: MemoryObjectSendStream[_RpcControlEvent],
        write_event: RpcEventWriter,
        publish: ProjectFilesPublisher,
        session: JsonlSession | None = None,
    ) -> _RpcRunningCommand | None:
        """Start one cancellable auxiliary request, or report bounded busy failure.

        Args:
            command (GetProjectFilesCommand | GetGitDiffCommand): Request and correlation ID.
            task_group (TaskGroup): Host group gated on initial lifecycle publication.
            send (MemoryObjectSendStream): Coordinator completion channel.
            write_event (RpcEventWriter): Started and terminal lifecycle event sink.
            publish (ProjectFilesPublisher): Host publication gate checking current policy.
            session (JsonlSession | None): The selected session, whose edit and write
                calls a Git diff attributes files to.

        Returns:
            _RpcRunningCommand | None: Cancellable request, or None after busy rejection.
        """

        lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
        if isinstance(command, GetGitDiffCommand):
            slot = self._git_diff
        elif command.directory is not None:
            slot = self._directory_scan
        else:
            slot = self._catalog_scan
        if slot.request_scope is not None or slot.worker_lock.locked():
            lifecycle.fail("Project file discovery is busy; retry after the active scan stops")
            return None
        scope = anyio.CancelScope()
        slot.request_scope = scope
        task_group.start_soon(
            self._run, lifecycle, scope, slot, send.clone(), publish, command, session
        )
        return _RpcRunningCommand(
            command_id=lifecycle.command_id, command_type=command.type, cancel_scope=scope
        )

    def _collect(
        self,
        slot: _ScanSlot,
        config: FileIndexConfig,
        cancelled: Event,
        command_id: str,
        generation: int,
        command: GetProjectFilesCommand | GetGitDiffCommand,
        session: JsonlSession | None,
        on_progress: Callable[[ProjectSnapshot], None] | None = None,
    ) -> RpcProjectFilesReported | RpcGitDiffReported:
        if cancelled.is_set():
            raise ProjectScanCancelled
        # A cancelled task can leave the thread pool before its callable starts.
        # Late starters observe cancellation without taking an admission slot.
        if not slot.worker_lock.acquire(blocking=False):
            raise ProjectScanCancelled
        try:
            if cancelled.is_set():
                raise ProjectScanCancelled
            if isinstance(command, GetGitDiffCommand):
                return collect_git_diff(
                    config.context,
                    cancelled,
                    command_id,
                    generation,
                    _read_session_edits(session, config.context),
                )
            if command.directory is not None:
                snapshot = collect_project_directory(config, command.directory, cancelled=cancelled)
            elif on_progress is not None:
                snapshot = collect_project_snapshot(
                    config, cancelled=cancelled, on_progress=on_progress
                )
            else:
                snapshot = collect_project_snapshot(config, cancelled=cancelled)
            report = project_files_report(
                snapshot, command_id=command_id, generation=generation, directory=command.directory
            )
            if cancelled.is_set():
                raise ProjectScanCancelled
            return report
        finally:
            slot.worker_lock.release()

    async def _collect_progressively(
        self,
        slot: _ScanSlot,
        config: FileIndexConfig,
        cancelled: Event,
        command_id: str,
        generation: int,
        command: GetProjectFilesCommand,
        publish: ProjectFilesPublisher,
        scope: anyio.CancelScope,
    ) -> RpcProjectFilesReported | RpcGitDiffReported:
        # The command task publishes every report. Even a committed partial report
        # waiting for output finishes before the command can publish its terminal.
        send, receive = anyio.create_memory_object_stream[RpcProjectFilesReported](0)
        result: RpcProjectFilesReported | RpcGitDiffReported | Exception | None = None

        def report_progress(snapshot: ProjectSnapshot) -> None:
            report = project_files_report(
                snapshot, command_id=command_id, generation=generation, in_progress=True
            )
            anyio.from_thread.run(send.send, report)

        async def collect() -> None:
            nonlocal result
            async with send:
                try:
                    result = await anyio.to_thread.run_sync(
                        self._collect,
                        slot,
                        config,
                        cancelled,
                        command_id,
                        generation,
                        command,
                        None,
                        report_progress,
                        abandon_on_cancel=True,
                    )
                except Exception as exc:
                    result = exc

        async with receive, anyio.create_task_group() as group:
            group.start_soon(collect)
            async for report in receive:
                if not await publish(report, scope):
                    group.cancel_scope.cancel()
                    break

        if isinstance(result, Exception):
            raise result
        if result is None:
            raise ProjectScanCancelled
        return result

    async def _run(
        self,
        lifecycle: RpcCommandLifecycle,
        scope: anyio.CancelScope,
        slot: _ScanSlot,
        send: MemoryObjectSendStream[_RpcControlEvent],
        publish: ProjectFilesPublisher,
        command: GetProjectFilesCommand | GetGitDiffCommand,
        session: JsonlSession | None,
    ) -> None:
        cancelled = Event()
        ok = False
        error: str | None = None
        try:
            with scope:
                # Requests arriving during a trust transition wait for its outcome
                # rather than requiring the client to infer readiness from UI events.
                await self._ready.wait()
                generation = self.generation
                config = FileIndexConfig(root=self._context.cwd, context=self._context)
                if isinstance(command, GetProjectFilesCommand) and command.progressive:
                    config = replace(config, timeout_seconds=_CATALOG_TIMEOUT_SECONDS)
                    with anyio.fail_after(config.timeout_seconds):
                        report = await self._collect_progressively(
                            slot,
                            config,
                            cancelled,
                            lifecycle.command_id,
                            generation,
                            command,
                            publish,
                            scope,
                        )
                else:
                    with anyio.fail_after(
                        6 if isinstance(command, GetGitDiffCommand) else config.timeout_seconds
                    ):
                        report = await anyio.to_thread.run_sync(
                            self._collect,
                            slot,
                            config,
                            cancelled,
                            lifecycle.command_id,
                            generation,
                            command,
                            session,
                            abandon_on_cancel=True,
                        )
                ok = await publish(report, scope)
        except (ProjectScanTimedOut, TimeoutError):
            error = "Project file discovery timed out; retry to refresh"
        except ProjectScanCancelled:
            error = "Project file discovery cancelled"
        except anyio.get_cancelled_exc_class():
            error = "Project file discovery cancelled"
        except Exception:
            # Neither protected names nor exceptions containing absolute paths
            # belong in the wire, terminal error text, or debug output.
            error = (
                "Git diff unavailable: no HEAD commit, failed Git read, or metadata over budget"
                if isinstance(command, GetGitDiffCommand)
                else "Project file discovery unavailable"
            )
        finally:
            cancelled.set()
            slot.request_scope = None
            if not ok and error is None:
                error = "Project file discovery cancelled"
            lifecycle.finish(ok=ok, error=error)
            with anyio.CancelScope(shield=True):
                async with send:
                    await send.send(
                        _RpcCommandCompleted(
                            command_id=lifecycle.command_id,
                            command_type=command.type,
                            ok=ok,
                            history=None,
                            entry_count=0,
                        )
                    )


def _read_session_edits(
    session: JsonlSession | None, context: ToolContext
) -> dict[Path, tuple[RpcGitDiffEdit, ...]]:
    # Attribution only labels the snapshot: a session not yet written, or one that
    # cannot be read or attributed, leaves every file unmarked rather than failing
    # the diff for the rest of the session.
    if session is None or not session.path.is_file():
        return {}
    try:
        return session_edits(session.read_active_path(), context)
    except Exception:
        return {}
