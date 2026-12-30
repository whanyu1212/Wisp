"""Shell command built-in tool."""

from __future__ import annotations

import asyncio
import math
import os
from collections.abc import Mapping, Sequence
from copy import copy, deepcopy
from dataclasses import dataclass, replace
from typing import Final, Literal, cast, overload

import anyio

from wisp.tools.base import ToolArguments, ToolInputSchema, ToolSafety
from wisp.tools.common import _optional_bool, _optional_int, _required_string
from wisp.tools.context import SCRATCH_ENVIRONMENT_VARIABLE, ToolContext
from wisp.tools.output_store import SavedOutput, SavedStream, SaveStatus, saved_output_notice
from wisp.tools.result import ToolArgumentError, ToolError, ToolResult
from wisp.tools.shell.diagnostics import (
    ExitHint,
    command_diagnostic,
    shell_outcome,
    unguarded_edit_check,
)
from wisp.tools.shell.process import _format_process_output_preview, _run_shell
from wisp.tools.shell.seatbelt import ProcessAuthority, activate_seatbelt
from wisp.tools.shell.supervisor import PollUntil, ProcessSupervisor, ProcessUpdate
from wisp.tools.shell.verification import CheckDiagnostic
from wisp.tools.shell.working_directory import command_context
from wisp.tools.truncation import TruncatedText, truncate_text_tail

_DEFAULT_PROCESS_SUPERVISOR: Final = object()
_DEFAULT_BASH_TIMEOUT_SECONDS = 30
_DEFAULT_MANAGED_LIFETIME_SECONDS = 300.0
_DEFAULT_MANAGED_YIELD_SECONDS = 1.0
_DEFAULT_MANAGED_WAIT_SECONDS = 0.0
# Upper bounds keep a mistyped or runaway value from tying up a call or a process
# slot indefinitely. Longer work belongs in operation=start, which can run for a day.
_MAX_BASH_TIMEOUT_SECONDS = 3_600
_MAX_MANAGED_LIFETIME_SECONDS = 86_400
_MAX_MANAGED_WAIT_SECONDS = 600
_BACKGROUND_STOPPED_NOTICE = (
    "[Processes the command left running were stopped when it exited. "
    "To keep a process running, use operation=start and run it in the foreground.]"
)

# Notices are held for the next prompt; within this turn, only a poll sees the exit.
_EXIT_NOTICE_PROMISED = (
    "[You will be told when this process stops, with the next prompt, if it is still "
    "running when this turn ends. To wait for it now, poll with until=exit.]"
)
_MOVED_NOTICE_PROMISED = (
    "[The user moved this command to the background; it is still running under the "
    "process_id above. You will be told when it stops, with the next prompt. Poll it to "
    "read its output, or with until=exit to wait for it.]"
)
_MOVED_NOTICE_UNAVAILABLE = (
    "[The user moved this command to the background; it is still running under the "
    "process_id above. Poll it to read its output and see when it stops.]"
)
_EXIT_NOTICE_UNAVAILABLE = (
    "[Exit notices are not available here; poll this process to see when it stops.]"
)
_SHORT_POLL_MAX_SECONDS = 2.0
_SHORT_POLL_NOTICE = (
    "[Process is still running with no new output after a short poll. "
    "Use wait_seconds=30-120 with until=exit to wait for completion instead of "
    "repeating short polls.]"
)

BashOperation = Literal["run", "start", "poll", "cancel", "verify"]
_FIELDS: Final[dict[BashOperation, tuple[str, ...]]] = {
    "run": ("command", "cwd", "timeout"),
    "verify": ("steps", "stop_on_failure", "cwd", "timeout"),
    "start": ("command", "cwd", "lifetime_seconds", "yield_seconds", "until", "notify_on_exit"),
    "poll": ("process_id", "wait_seconds", "until"),
    "cancel": ("process_id",),
}


@dataclass(frozen=True)
class _StartOptions:
    lifetime: float
    initial_wait: float
    until: PollUntil
    notify: bool


VERIFY_GUIDELINE = "Use operation=verify for independent foreground checks that fit the deadline."
SCRIPT_CHECKS = "Run checks in separate bash calls and check each exit before continuing."
_VERIFY_DESCRIPTION = (
    "Use operation=verify for 1-8 independent checks in sequence. Each step has its "
    "own shell, approval, command, optional timeout and result. The total timeout "
    "includes approvals. Stops at first nonzero exit unless stop_on_failure=false. "
)


class BashTool:
    """Run shell commands in the tool working directory."""

    name = "bash"
    safety: ToolSafety = "command"
    description = (
        "Run a command in bash (or /bin/sh where bash is not installed) and capture stdout, "
        "stderr, and an explicit completion exit code. "
        "Set cwd to a workspace subdirectory instead of using cd and shell composition. "
        "For an Auto commands external read grant, use /bin/ls or /bin/cat with "
        "one absolute path and no flags; keep cwd in the workspace. "
        "For automatic offline Python tests use uv run --no-sync pytest or python -m pytest; "
        "avoid environment assignments and shell redirects (output is captured already). "
        f"{_VERIFY_DESCRIPTION}"
        "Use operation=start to launch a resumable command, operation=poll to read incremental "
        "output by process_id, and operation=cancel to terminate it. "
        "A poll with wait_seconds returns at the next output; pass until=exit to wait for the "
        "process to finish instead, such as for a watcher that prints progress. Use reasonable "
        "wait_seconds (for example 30-120 with until=exit) for builds or tests rather than "
        "0.1-1s busy-polling loops. "
        "A run defaults to 30s. For long checks use start with an explicit lifetime_seconds "
        "(default 300s). A shell timeout and Wisp's deadline both apply. Poll the same "
        "process_id while running. Waiting does not extend its lifetime. "
        "For work whose result you need but need not wait on, such as CI checks or a long "
        "build, start it with notify_on_exit=true; the start result says whether you will be "
        "told when it stops, so you do not need to poll immediately when deferring the wait. "
        "Pass long text such as commit messages or pull request bodies as a file "
        "(git commit -F, gh pr create --body-file) rather than through $(cat <<EOF ...), "
        "which macOS's bash 3.2 misparses when the text has quotes."
    )
    input_schema: ToolInputSchema = {
        "type": "object",
        "additionalProperties": False,
        "properties": {
            "operation": {
                "type": "string",
                "enum": ["run", "start", "poll", "cancel", "verify"],
                "default": "run",
                "description": (
                    "Lifecycle action: run (blocking), start (background), poll (read/wait), "
                    "cancel, or verify (sequential checks)."
                ),
            },
            "steps": {
                "description": "Independent commands to verify sequentially in fresh shells.",
                "type": "array",
                "minItems": 1,
                "maxItems": 8,
                "items": {
                    "type": "object",
                    "additionalProperties": False,
                    "properties": {
                        "command": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Foreground command for this step.",
                        },
                        "timeout": {
                            "description": "Step limit in seconds within the overall deadline.",
                            "type": "integer",
                            "minimum": 1,
                            "maximum": _MAX_BASH_TIMEOUT_SECONDS,
                        },
                    },
                    "required": ["command"],
                },
            },
            "stop_on_failure": {
                "type": "boolean",
                "default": True,
                "description": "Stop on a nonzero exit. Tool errors always stop verification.",
            },
            "command": {
                "type": "string",
                "description": (
                    "Shell command to execute (required for operation=run and operation=start)."
                ),
            },
            "cwd": {
                "type": "string",
                "description": "Run/start/verify cwd within workspace, relative to session cwd.",
            },
            "timeout": {
                "type": "integer",
                "minimum": 1,
                "maximum": _MAX_BASH_TIMEOUT_SECONDS,
                "default": 30,
                "description": "Seconds for run or all steps, including approvals.",
            },
            "process_id": {
                "type": "string",
                "description": (
                    "Exact managed process_id returned by operation=start "
                    "(required for poll/cancel)."
                ),
            },
            "lifetime_seconds": {
                "type": "number",
                "exclusiveMinimum": 0,
                "maximum": _MAX_MANAGED_LIFETIME_SECONDS,
                "default": 300,
                "description": "Maximum total runtime in seconds for an operation=start process.",
            },
            "yield_seconds": {
                "type": "number",
                "minimum": 0,
                "maximum": _MAX_MANAGED_WAIT_SECONDS,
                "default": 1,
                "description": (
                    "Seconds operation=start waits for initial output before returning process_id."
                ),
            },
            "wait_seconds": {
                "type": "number",
                "minimum": 0,
                "maximum": _MAX_MANAGED_WAIT_SECONDS,
                "default": 0,
                "description": (
                    "Seconds operation=poll waits before returning. Use 30-120 with until=exit "
                    "for builds or tests; avoid 0.1-1s polling loops."
                ),
            },
            "until": {
                "type": "string",
                "enum": ["output", "exit"],
                "default": "output",
                "description": (
                    "For start and poll, return on 'output' (next chunk) or 'exit' (completion), "
                    "bounded by yield_seconds or wait_seconds respectively."
                ),
            },
            "notify_on_exit": {
                "type": "boolean",
                "default": False,
                "description": (
                    "If true on operation=start, Wisp notifies you on the next prompt when the "
                    "process stops; no immediate poll loop is needed."
                ),
            },
        },
        "oneOf": [
            {
                "properties": {"operation": {"enum": ["run"]}},
                "required": ["command"],
            },
            {
                "properties": {"operation": {"enum": ["start"]}},
                "required": ["operation", "command"],
            },
            {
                "properties": {"operation": {"enum": ["poll"]}},
                "required": ["operation", "process_id"],
            },
            {
                "properties": {"operation": {"enum": ["cancel"]}},
                "required": ["operation", "process_id"],
            },
            {
                "properties": {"operation": {"enum": ["verify"]}},
                "required": ["operation", "steps"],
            },
        ],
    }

    @overload
    def __init__(self) -> None: ...

    @overload
    def __init__(self, process_supervisor: ProcessSupervisor | None) -> None: ...

    def __init__(
        self,
        process_supervisor: ProcessSupervisor | None | object = _DEFAULT_PROCESS_SUPERVISOR,
    ) -> None:
        if process_supervisor is _DEFAULT_PROCESS_SUPERVISOR:
            process_supervisor = ProcessSupervisor(max_processes=1)
        self._process_supervisor = cast(ProcessSupervisor | None, process_supervisor)
        self._process_grants: dict[str, ProcessAuthority] = {}

    def script_view(self) -> BashTool:
        """Project the built-in contract for discovery and Monty type checking.

        Returns:
            BashTool: A metadata copy. Execution still uses the registered tool.
        """
        view = copy(self)
        view.description = self.description.replace(_VERIFY_DESCRIPTION, SCRIPT_CHECKS + " ")
        schema = deepcopy(dict(self.input_schema))
        # These are the built-in schema literals above, never server-provided JSON.
        properties = cast(dict[str, dict[str, object]], schema["properties"])
        for field in ("steps", "stop_on_failure"):
            del properties[field]
        properties["operation"].update(
            enum=[op for op in _FIELDS if op != "verify"],
            description="Run a foreground command or start, poll or cancel a background process.",
        )
        properties["cwd"]["description"] = (
            "Run/start cwd within workspace, relative to session cwd."
        )
        properties["timeout"]["description"] = "Seconds for a foreground command."
        branches = cast(list[dict[str, object]], schema["oneOf"])
        schema["oneOf"] = [
            branch
            for branch in branches
            if branch["properties"] != {"operation": {"enum": ["verify"]}}
        ]
        view.input_schema = schema
        return view

    async def aclose(self) -> None:
        """Retry and release any retained default-supervisor process cleanup."""

        if self._process_supervisor is not None:
            await self._process_supervisor.aclose()
        self._process_grants.clear()

    def can_control(
        self, arguments: Mapping[str, object], context: ToolContext, authority: ProcessAuthority
    ) -> bool:
        """Check control of a retained sandboxed job without consuming its output.

        Args:
            arguments (Mapping[str, object]): Exact poll/cancel arguments.
            context (ToolContext): Current conversation and workspace boundary.
            authority (ProcessAuthority): Live consent identity and generation.

        Returns:
            bool: Whether this tool still owns the job for that authority. Unknown,
            unrestricted, hidden, and differently scoped jobs do not qualify.
        """
        operation = arguments.get("operation")
        allowed = {"operation", "process_id"}
        if operation == "poll":
            allowed |= {"wait_seconds", "until"}
        elif operation != "cancel":
            return False

        # Ordinary commands load the validator in the command preflight worker.
        from jsonschema import Draft202012Validator

        if (
            set(arguments) - allowed
            or not Draft202012Validator(self.input_schema).is_valid(dict(arguments))
            or any(
                isinstance(value, float) and not math.isfinite(value)
                for value in arguments.values()
            )
            or not authority.active(context)
            or self._process_supervisor is None
        ):
            return False
        process_id = arguments.get("process_id")
        if not isinstance(process_id, str):
            return False
        self._prune_process_grants()
        grant = self._process_grants.get(process_id)
        return grant is not None and grant.matches(authority)

    def _prune_process_grants(self) -> None:
        if self._process_supervisor is not None:
            visible = {process.process_id for process in self._process_supervisor.processes()}
            self._process_grants = {
                key: value for key, value in self._process_grants.items() if key in visible
            }

    def _remember_process(self, process_id: str, context: ToolContext) -> None:
        if context.command_sandbox is not None and context.process_authority is not None:
            self._prune_process_grants()
            self._process_grants[process_id] = context.process_authority

    def check_arguments(self, arguments: ToolArguments, *, script: bool = False) -> str | None:
        """Reject invalid shell proposals before asking for permission.

        Args:
            arguments (ToolArguments): Proposed operation and fields.
            script (bool): Limit recovery advice to operations available in scripts.

        Returns:
            str | None: A validation problem, or None for valid arguments.
        """
        try:
            operation = _validate_fields(arguments, script=script)
            if operation == "verify":
                verification_plan(arguments)
            elif operation == "run":
                _run_timeout(arguments)
            elif operation == "start":
                _start_options(arguments)
            elif operation == "poll":
                _poll_wait(arguments)
                _poll_until(arguments)
        except ToolArgumentError as exc:
            return str(exc)
        return None

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        sandbox = context.command_sandbox
        try:
            operation = _validate_fields(arguments)
            context = command_context(arguments, context)
            authority = context.process_authority
            if authority is not None:
                if not authority.active(context):
                    raise ToolError("Automatic command consent was revoked before execution.")
                if arguments.get("operation") in {"poll", "cancel"} and not self.can_control(
                    arguments, context, authority
                ):
                    raise ToolError("Automatic process control no longer owns this job.")
            with activate_seatbelt(sandbox):
                return await self._dispatch(operation, arguments, context)
        finally:
            # No-op once _create_shell_process claimed the ephemeral dir onto the process;
            # guarantees cleanup on any pre-spawn validation, capacity, or launch error.
            if sandbox is not None:
                sandbox.cleanup()

    async def _dispatch(
        self, operation: BashOperation, arguments: ToolArguments, context: ToolContext
    ) -> ToolResult:
        if operation == "run":
            return await self._run_to_completion(arguments, context)
        if operation == "start":
            return await self._start(arguments, context)
        if operation == "poll":
            return await self._poll(arguments, context)
        if operation == "verify":
            raise ToolArgumentError(
                "Verification requires the session's per-step approval channel."
            )
        return await self._cancel(arguments, context)

    async def _run_to_completion(
        self, arguments: ToolArguments, context: ToolContext
    ) -> ToolResult:
        command = _required_string(arguments, "command")
        timeout = _run_timeout(arguments)

        if self._process_supervisor is None:
            # Preserve the direct-construction and monkeypatch seam used by
            # embeddings and focused tool tests. Runtime-built Bash tools receive
            # the shared supervisor below.
            result = await _run_shell(
                command,
                cwd=context.cwd,
                timeout=float(timeout),
                max_output_bytes=context.max_output_bytes,
                env=_command_environment(context),
            )
        elif context.background_request is None:
            result = await self._process_supervisor.run_to_completion(
                command,
                cwd=context.cwd,
                timeout=float(timeout),
                max_output_bytes=context.max_output_bytes,
                env=_command_environment(context),
                progress=context.progress,
            )
        else:
            outcome = await self._process_supervisor.run_to_completion(
                command,
                cwd=context.cwd,
                timeout=float(timeout),
                max_output_bytes=context.max_output_bytes,
                env=_command_environment(context),
                progress=context.progress,
                background=context.background_request,
            )
            if isinstance(outcome, ProcessUpdate):
                self._remember_process(outcome.process_id, context)
                moved = await _managed_update_result(outcome, context=context)
                notice = (
                    _MOVED_NOTICE_PROMISED
                    if self._process_supervisor.has_exit_listener
                    else _MOVED_NOTICE_UNAVAILABLE
                )
                return replace(moved, text=f"{moved.text}\n{notice}")
            result = outcome
        stdout = truncate_text_tail(
            result.stdout,
            max_bytes=context.max_output_bytes,
            max_lines=context.max_output_lines,
            input_truncated=result.stdout_truncated,
        )
        stderr = truncate_text_tail(
            result.stderr,
            max_bytes=context.max_output_bytes,
            max_lines=context.max_output_lines,
            input_truncated=result.stderr_truncated,
        )
        stopped_notice = _BACKGROUND_STOPPED_NOTICE if result.background_stopped else None
        diagnostic = command_diagnostic(
            command,
            result.exit_code,
            result.stdout,
            result.stderr,
            incomplete=result.stdout_truncated or result.stderr_truncated,
        )
        result_notice = _join_notices(_render_hint(diagnostic, context), stopped_notice) or None

        def format_output(notice: str | None) -> TruncatedText:
            # Format from the captured streams rather than the per-stream bounded copies
            # so the text carries one truncation marker, between its start and its end.
            return _format_process_output_preview(
                result,
                max_bytes=context.max_output_bytes,
                max_lines=context.max_output_lines,
                notice=notice,
            )

        output = format_output(result_notice)
        stdout_truncated = result.stdout_truncated or stdout.truncated
        stderr_truncated = result.stderr_truncated or stderr.truncated
        saved_streams: tuple[tuple[str, SaveStatus | None], ...] = ()
        # An optional hint must not force otherwise complete output into the store.
        if (
            output.truncated
            and result_notice != stopped_notice
            and not (stdout_truncated or stderr_truncated)
        ):
            plain = format_output(stopped_notice)
            if not plain.truncated:
                output = plain
        if stdout_truncated or stderr_truncated or output.truncated:
            saved_streams = await _save_streams(
                stdout=result.stdout_saved, stderr=result.stderr_saved
            )
            if saved_notice := saved_output_notice(saved_streams):
                output = format_output(_saved_notice(saved_notice, result_notice, context))
        stdout_dropped_bytes = result.stdout_dropped_bytes + _additional_dropped_bytes(
            result.stdout,
            stdout,
            retained_source_bytes=result.stdout_retained_bytes,
            source_byte_lengths=result.stdout_source_byte_lengths,
        )
        stderr_dropped_bytes = result.stderr_dropped_bytes + _additional_dropped_bytes(
            result.stderr,
            stderr,
            retained_source_bytes=result.stderr_retained_bytes,
            source_byte_lengths=result.stderr_source_byte_lengths,
        )
        data: dict[str, object] = {
            "exit_code": result.exit_code,
            "output_has_exit_status": True,
            "stdout": stdout.text,
            "stderr": stderr.text,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "stdout_dropped_bytes": stdout_dropped_bytes,
            "stderr_dropped_bytes": stderr_dropped_bytes,
        }
        if label := shell_outcome(diagnostic, result.exit_code):
            data["shell_outcome"] = label
        data.update(_saved_output_ids(saved_streams))
        return ToolResult(
            text=output.text,
            data=data,
            truncated=(stdout_truncated or stderr_truncated or output.truncated),
        )

    async def _start(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        supervisor = self._require_process_supervisor("start")
        command = _required_string(arguments, "command")
        options = _start_options(arguments)
        process_id = await supervisor.start(
            command,
            cwd=context.cwd,
            timeout=options.lifetime,
            max_retained_bytes=context.max_output_bytes,
            max_retained_lines=context.max_output_lines,
            env=_command_environment(context),
            notify_on_exit=options.notify,
        )
        self._remember_process(process_id, context)
        try:
            update = await supervisor.poll(
                process_id, wait_seconds=options.initial_wait, until=options.until
            )
        except asyncio.CancelledError:
            with anyio.CancelScope(shield=True):
                await supervisor.cancel(process_id)
            raise
        result = await _managed_update_result(update, context=context)
        if not options.notify or update.state != "running":
            return result
        notice = _EXIT_NOTICE_PROMISED if supervisor.has_exit_listener else _EXIT_NOTICE_UNAVAILABLE
        return replace(result, text=f"{result.text}\n{notice}")

    async def _poll(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        supervisor = self._require_process_supervisor("poll")
        process_id = _required_string(arguments, "process_id")
        wait_seconds = _poll_wait(arguments)
        update = await supervisor.poll(
            process_id, wait_seconds=wait_seconds, until=_poll_until(arguments)
        )
        result = await _managed_update_result(update, context=context)
        if (
            update.state == "running"
            and 0 < wait_seconds <= _SHORT_POLL_MAX_SECONDS
            and not update.stdout
            and not update.stderr
        ):
            return replace(result, text=f"{result.text}\n{_SHORT_POLL_NOTICE}")
        return result

    async def _cancel(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        supervisor = self._require_process_supervisor("cancel")
        process_id = _required_string(arguments, "process_id")
        update = await supervisor.cancel(process_id)
        return await _managed_update_result(update, context=context)

    def _require_process_supervisor(self, operation: BashOperation) -> ProcessSupervisor:
        if self._process_supervisor is None:
            raise ToolError(f"bash.operation={operation} requires a process supervisor")
        return self._process_supervisor


def _command_environment(context: ToolContext) -> dict[str, str]:
    # A command's output goes to the provider and the transcript, so one `env`
    # would publish the keys Wisp itself authenticates with.
    environment = {
        name: value
        for name, value in os.environ.items()
        if name not in context.withheld_environment
    }
    # An inherited value (Wisp run from a Wisp command) names another session's folder.
    environment.pop(SCRATCH_ENVIRONMENT_VARIABLE, None)
    if context.scratch_root is not None:
        environment[SCRATCH_ENVIRONMENT_VARIABLE] = str(context.scratch_root)
    return environment


def _poll_until(arguments: ToolArguments) -> PollUntil:
    value = arguments.get("until")
    if value is None:
        return "output"
    if value not in ("output", "exit"):
        raise ToolArgumentError("bash.until must be one of: output, exit")
    return value


def _validate_fields(arguments: ToolArguments, *, script: bool = False) -> BashOperation:
    """Validate the same fields at preflight and direct dispatch, without filesystem access."""
    value = arguments.get("operation", "run")
    if not isinstance(value, str):
        raise ToolArgumentError("bash.operation must be a string")
    if value not in _FIELDS:
        if script:
            raise ToolArgumentError("bash.operation must be one of: run, start, poll, cancel")
        raise ToolArgumentError("bash.operation must be one of: run, start, poll, cancel, verify")
    operation = value
    allowed = _FIELDS[operation]
    if any(key != "operation" and key not in allowed for key in arguments):
        # Even an unknown field name can contain sensitive data.
        raise ToolArgumentError(
            f"Unexpected argument for bash.operation={operation}. "
            f"Allowed fields: operation, {', '.join(allowed)}."
        )
    for name in allowed:
        if name in arguments and arguments[name] is None:
            raise ToolArgumentError(f"bash.{name} cannot be null")
    if operation != "verify":
        required = "command" if operation in ("run", "start") else "process_id"
        _check_string(arguments, required)
        if required == "command" and unguarded_edit_check(_required_string(arguments, required)):
            if script:
                raise ToolArgumentError("A failed edit would still run the check. " + SCRIPT_CHECKS)
            raise ToolArgumentError(
                "A failed Python edit would still run the following check. Use separate calls "
                "or operation=verify with stop_on_failure=true, or explicitly guard the exit."
            )
    if "cwd" in arguments:
        _check_string(arguments, "cwd")
    return operation


@dataclass(frozen=True, slots=True)
class VerificationPlan:
    """Validated, detached foreground arguments, in execution order."""

    steps: tuple[dict[str, object], ...]
    timeout: int
    stop_on_failure: bool


def verification_plan(arguments: ToolArguments) -> VerificationPlan:
    """Validate every step before any command can request approval or run."""
    steps = arguments.get("steps")
    if not isinstance(steps, list) or not 1 <= len(steps) <= 8:
        raise ToolArgumentError("bash.verify requires 1 to 8 steps")
    stop = arguments.get("stop_on_failure", True)
    if type(stop) is not bool:
        raise ToolArgumentError("bash.stop_on_failure must be boolean")
    total = _run_timeout(arguments)
    children: list[dict[str, object]] = []
    for index, step in enumerate(steps, 1):
        if not isinstance(step, dict) or set(step) - {"command", "timeout"}:
            raise ToolArgumentError(f"Step {index} needs a command and optional timeout only")
        child: dict[str, object] = {"operation": "run", "timeout": total, **step}
        if "cwd" in arguments:
            child["cwd"] = arguments["cwd"]
        _validate_fields(child)
        child["timeout"] = min(total, _run_timeout(child))
        children.append(child)
    return VerificationPlan(tuple(children), total, stop)


def _check_string(arguments: ToolArguments, key: str) -> None:
    if "\x00" in _required_string(arguments, key):
        raise ToolArgumentError(f"bash.{key} cannot contain NUL")


def _run_timeout(arguments: ToolArguments) -> int:
    timeout = _optional_int(arguments, "timeout", default=_DEFAULT_BASH_TIMEOUT_SECONDS)
    if timeout is None or not 1 <= timeout <= _MAX_BASH_TIMEOUT_SECONDS:
        raise ToolArgumentError(
            f"bash.timeout must be from 1 to {_MAX_BASH_TIMEOUT_SECONDS} seconds; "
            "use operation=start for longer commands"
        )
    return timeout


def _start_options(arguments: ToolArguments) -> _StartOptions:
    lifetime_seconds = _optional_number(
        arguments,
        "lifetime_seconds",
        default=_DEFAULT_MANAGED_LIFETIME_SECONDS,
    )
    yield_seconds = _optional_number(
        arguments,
        "yield_seconds",
        default=_DEFAULT_MANAGED_YIELD_SECONDS,
    )
    if lifetime_seconds is None or not 0 < lifetime_seconds <= _MAX_MANAGED_LIFETIME_SECONDS:
        raise ToolArgumentError(
            "bash.lifetime_seconds must be greater than zero and at most "
            f"{_MAX_MANAGED_LIFETIME_SECONDS}"
        )
    if yield_seconds is None or not 0 <= yield_seconds <= _MAX_MANAGED_WAIT_SECONDS:
        raise ToolArgumentError(f"bash.yield_seconds must be from 0 to {_MAX_MANAGED_WAIT_SECONDS}")
    until = _poll_until(arguments)
    notify_on_exit = _optional_bool(arguments, "notify_on_exit", default=False)
    return _StartOptions(lifetime_seconds, yield_seconds, until, notify_on_exit)


def _poll_wait(arguments: ToolArguments) -> float:
    wait_seconds = _optional_number(
        arguments,
        "wait_seconds",
        default=_DEFAULT_MANAGED_WAIT_SECONDS,
    )
    if wait_seconds is None or not 0 <= wait_seconds <= _MAX_MANAGED_WAIT_SECONDS:
        raise ToolArgumentError(f"bash.wait_seconds must be from 0 to {_MAX_MANAGED_WAIT_SECONDS}")
    return wait_seconds


def _optional_number(
    arguments: ToolArguments,
    name: str,
    *,
    default: float | None = None,
) -> float | None:
    value = arguments.get(name)
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int | float):
        raise ToolArgumentError(f"bash.{name} must be a number")
    try:
        number = float(value)
    except OverflowError as exc:
        raise ToolArgumentError(f"bash.{name} must be finite") from exc
    if not math.isfinite(number):
        raise ToolArgumentError(f"bash.{name} must be finite")
    return number


async def _save_streams(
    *, stdout: SavedStream | None, stderr: SavedStream | None
) -> tuple[tuple[str, SaveStatus | None], ...]:
    """Save the full streams behind a truncated result and return where they went."""

    return tuple(
        [
            (name, await stream.save())
            for name, stream in (("stdout", stdout), ("stderr", stderr))
            if stream is not None
        ]
    )


def _saved_output_ids(
    saved_streams: Sequence[tuple[str, SaveStatus | None]],
) -> dict[str, str]:
    return {
        f"{name}_output_id": status.output_id
        for name, status in saved_streams
        if isinstance(status, SavedOutput)
    }


def _join_notices(*notices: str | None) -> str:
    return " ".join(notice for notice in notices if notice)


def _saved_notice(saved: str, hint: str | None, context: ToolContext) -> str:
    """Keep the output handle when an optional diagnostic would crowd it out."""
    combined = _join_notices(saved, hint)
    return combined if len(combined.encode()) + 1 < context.max_output_bytes else saved


def _render_hint(hint: ExitHint | CheckDiagnostic | None, context: ToolContext) -> str | None:
    if isinstance(hint, CheckDiagnostic):
        advice = hint.recovery()
        return f"[{hint.summary()}]" + (f" [{advice}]" if advice else "")
    if hint is not ExitHint.HEREDOC:
        return hint
    where = (
        ""
        if context.scratch_root is None
        else f", in ${SCRATCH_ENVIRONMENT_VARIABLE} when it does not belong to the project"
    )
    return hint.replace("{where}", where)


async def _managed_update_result(update: ProcessUpdate, *, context: ToolContext) -> ToolResult:
    stdout = truncate_text_tail(
        update.stdout,
        max_bytes=context.max_output_bytes,
        max_lines=context.max_output_lines,
    )
    stderr = truncate_text_tail(
        update.stderr,
        max_bytes=context.max_output_bytes,
        max_lines=context.max_output_lines,
    )
    stdout_truncated = update.stdout_truncated or stdout.truncated
    stderr_truncated = update.stderr_truncated or stderr.truncated
    hint = _render_hint(update.exit_hint, context)
    output = _format_managed_update(
        update, stdout=stdout.text, stderr=stderr.text, context=context, notice=hint
    )
    saved_streams: tuple[tuple[str, SaveStatus | None], ...] = ()
    if output.truncated and hint and not (stdout_truncated or stderr_truncated):
        plain = _format_managed_update(
            update, stdout=stdout.text, stderr=stderr.text, context=context, notice=None
        )
        if not plain.truncated:
            output = plain
    if stdout_truncated or stderr_truncated or output.truncated:
        saved_streams = await _save_streams(stdout=update.stdout_saved, stderr=update.stderr_saved)
        if saved_notice := saved_output_notice(saved_streams):
            output = _format_managed_update(
                update,
                stdout=stdout.text,
                stderr=stderr.text,
                context=context,
                notice=_saved_notice(saved_notice, hint, context),
            )
    stdout_dropped_bytes = update.stdout_dropped_bytes + _additional_dropped_bytes(
        update.stdout,
        stdout,
        retained_source_bytes=update.stdout_retained_bytes,
        source_byte_lengths=update.stdout_source_byte_lengths,
    )
    stderr_dropped_bytes = update.stderr_dropped_bytes + _additional_dropped_bytes(
        update.stderr,
        stderr,
        retained_source_bytes=update.stderr_retained_bytes,
        source_byte_lengths=update.stderr_source_byte_lengths,
    )
    data: dict[str, object] = {
        "process_id": update.process_id,
        "process_state": update.state,
        "process_error": update.error,
        "stdout": stdout.text,
        "stderr": stderr.text,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
        "stdout_dropped_bytes": stdout_dropped_bytes,
        "stderr_dropped_bytes": stderr_dropped_bytes,
        "output_has_exit_status": False,
    }
    if update.exit_code is not None:
        data["exit_code"] = update.exit_code
        if label := shell_outcome(update.exit_hint, update.exit_code):
            data["shell_outcome"] = label
    if update.started_at is not None:
        data["process_started_at"] = update.started_at
    if update.ended_at is not None:
        data["process_ended_at"] = update.ended_at
    data.update(_saved_output_ids(saved_streams))
    text = (
        f"{output.text}\n{_BACKGROUND_STOPPED_NOTICE}" if update.background_stopped else output.text
    )
    return ToolResult(
        text=text,
        data=data,
        truncated=stdout_truncated or stderr_truncated or output.truncated,
    )


def _additional_dropped_bytes(
    original: str,
    bounded: TruncatedText,
    *,
    retained_source_bytes: int | None = None,
    source_byte_lengths: Sequence[int] | None = None,
) -> int:
    if not bounded.truncated:
        return 0
    original_bytes = (
        retained_source_bytes
        if retained_source_bytes is not None
        else len(original.encode("utf-8"))
    )
    retained_bytes = _retained_source_bytes_after_truncation(
        original,
        bounded.text,
        source_byte_lengths=source_byte_lengths,
    )
    if retained_source_bytes is not None:
        retained_bytes = min(retained_bytes, retained_source_bytes)
    return max(0, original_bytes - retained_bytes)


def _retained_source_bytes_after_truncation(
    original: str,
    bounded_text: str,
    *,
    source_byte_lengths: Sequence[int] | None = None,
) -> int:
    marker = "[truncated]"
    if marker.startswith(bounded_text):
        return 0
    if source_byte_lengths is not None and len(source_byte_lengths) != len(original):
        source_byte_lengths = None

    candidates: list[tuple[str, Literal["prefix", "suffix"]]] = []
    if bounded_text.startswith(marker):
        tail = bounded_text.removeprefix(marker)
        candidates.append((tail.removeprefix(" "), "suffix"))
    if bounded_text.endswith(marker):
        prefix = bounded_text.removesuffix(marker)
        candidates.append((prefix, "prefix"))
        if prefix.endswith("\n"):
            candidates.append((prefix.removesuffix("\n"), "prefix"))
    if not candidates:
        candidates.append((bounded_text, "prefix"))
        candidates.append((bounded_text, "suffix"))

    retained_bytes = 0
    for candidate, position in candidates:
        if position == "prefix" and original.startswith(candidate):
            retained_bytes = max(
                retained_bytes,
                _candidate_source_bytes(
                    candidate,
                    source_byte_lengths=source_byte_lengths,
                    position=position,
                ),
            )
        if position == "suffix" and original.endswith(candidate):
            retained_bytes = max(
                retained_bytes,
                _candidate_source_bytes(
                    candidate,
                    source_byte_lengths=source_byte_lengths,
                    position=position,
                ),
            )
    return retained_bytes


def _candidate_source_bytes(
    candidate: str,
    *,
    source_byte_lengths: Sequence[int] | None,
    position: Literal["prefix", "suffix"],
) -> int:
    if source_byte_lengths is None:
        return len(candidate.encode("utf-8"))
    if position == "prefix":
        return sum(source_byte_lengths[: len(candidate)])
    return sum(source_byte_lengths[-len(candidate) :]) if candidate else 0


def _format_managed_update(
    update: ProcessUpdate,
    *,
    stdout: str,
    stderr: str,
    context: ToolContext,
    notice: str | None = None,
) -> TruncatedText:
    """Format a managed-process update within the output budget.

    Args:
        update (ProcessUpdate): The snapshot whose header and state are shown.
        stdout (str): Bounded stdout to show.
        stderr (str): Bounded stderr to show.
        context (ToolContext): Supplies the output budget.
        notice (str | None): A line after the output. It takes its room from the
            body budget so a later bounding pass cannot cut it, and is left out
            when the budget is too small.

    Returns:
        TruncatedText: The header, the tail of the output, and any notice.
    """

    header = _managed_update_header(update)
    parts: list[str] = []
    if stdout:
        parts.append(f"stdout:\n{stdout}")
    if stderr:
        parts.append(f"stderr:\n{stderr}")
    if not parts:
        if notice and len(notice.encode()) <= context.max_output_bytes and context.max_output_lines:
            return TruncatedText(f"{header}\n{notice}", truncated=False)
        return TruncatedText(header, truncated=False)
    if context.max_output_bytes <= 0 or context.max_output_lines <= 0:
        return TruncatedText(header, truncated=True)

    label_bytes, label_lines = _managed_output_label_overhead(
        has_stdout=bool(stdout),
        has_stderr=bool(stderr),
    )
    max_bytes = context.max_output_bytes
    max_lines = context.max_output_lines
    notice_bytes = len(notice.encode("utf-8")) + 1 if notice is not None else 0
    if notice is not None and notice_bytes < max_bytes and max_lines > 1:
        max_bytes -= notice_bytes
        max_lines -= 1
    else:
        notice = None
    body = truncate_text_tail(
        "\n".join(parts),
        max_bytes=max_bytes + label_bytes,
        max_lines=max_lines + label_lines,
    )
    notice_line = f"\n{notice}" if notice else ""
    return TruncatedText(f"{header}\n{body.text}{notice_line}", truncated=body.truncated)


def _managed_output_label_overhead(*, has_stdout: bool, has_stderr: bool) -> tuple[int, int]:
    byte_overhead = 0
    line_overhead = 0
    if has_stdout:
        byte_overhead += len(b"stdout:\n")
        line_overhead += 1
    if has_stderr:
        byte_overhead += len(b"stderr:\n")
        line_overhead += 1
    if has_stdout and has_stderr:
        byte_overhead += len(b"\n")
    return byte_overhead, line_overhead


def _managed_update_header(update: ProcessUpdate) -> str:
    if update.state == "running":
        return f"Process {update.process_id} is still running"
    if update.state == "completed":
        exit_code = update.exit_code if update.exit_code is not None else -1
        return f"Process {update.process_id} completed with exit code {exit_code}"
    if update.state == "timed_out":
        return f"Process {update.process_id} timed out"
    if update.state == "cancelled" and update.stopped_by_user:
        # As the exit notice words it, so the agent asks before starting it again.
        return f"Process {update.process_id} stopped by the user"
    if update.state == "cancelled":
        return f"Process {update.process_id} cancelled"
    if update.error:
        return f"Process {update.process_id} failed: {update.error}"
    return f"Process {update.process_id} failed"
