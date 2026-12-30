"""Measure one run from the JSON events `wisp -p --mode json` wrote."""

from __future__ import annotations

import json
import re
from collections import Counter
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from decimal import Decimal

from wisp.coding.tool_repetition import SKILL_REUSE_SUMMARY
from wisp.events import (
    AgentCompleted,
    AgentStarted,
    CompactionCompleted,
    ContextOverflow,
    ErrorEvent,
    KnownWispEvent,
    MessageCompleted,
    NestedToolCall,
    ProviderRetrying,
    QueueMessageInjected,
    RunOutcome,
    RunSetup,
    ToolExecutionEnded,
    ToolExecutionStarted,
    ToolNestedCallStarted,
    ToolResultReady,
    wisp_event_from_json,
)
from wisp.mcp.discovery import MCP_CALL
from wisp.tools.codemode.calls import CODEMODE
from wisp.tools.shell.diagnostics import ShellOutcome, result_outcome

# The codemode result's summary, as `tools/summary.py` writes it.
_NESTED_CALLS = re.compile(r"^codemode: (\d+) tool calls?\b")
# A failed script's result, as `tools/codemode/tool.py` heads it: the failure kind,
# then the type checker's diagnostic code or the exception's class.
_SCRIPT_FAILED = re.compile(r"^Script failed \((\w+)\): (?:error\[([\w-]+)\]|([A-Za-z_]\w*):)?")


@dataclass(slots=True)
class RunMetrics:
    """What a run did, from its events alone.

    Attributes:
        setup (RunSetup | None): The setup from `agent.started`.
        outcome (RunOutcome | None): The `agent.completed` outcome, or None when
            the run ended without one (a crash, or a forced stop).
        turns (int | None): Turns the run took, from `agent.completed`.
        model_requests (int): Completed top-level model requests.
        tool_rounds (int): Completed top-level requests that returned tool calls.
        tool_calls (Counter[str]): Calls started, by tool name.
        tool_errors (Counter[str]): Failed tool results, by `failure_code`
            (`unknown` when the result names none).
        commands (list[str]): Every `bash` command started, in order.
        shell_exits (int): Observed shell exit statuses, including successful exits.
        shell_timeouts (int): Confirmed shell deadlines from tool results, including managed jobs.
        nonzero_exits (int): Nonzero shell exits observed in tool results, counting
            a managed process once even when its final result is polled again.
        unclassified_exits (int): Nonzero exits without a recognized backend summary.
        repeated_failures (int): Matching failed calls since the last user or context reset.
        skill_reuses (int): Direct skill results shortened because full text was in context.
        input_tokens (int): Input tokens over all model responses.
        output_tokens (int): Output tokens over all model responses.
        cache_read_tokens (int): Input tokens served from the provider's cache.
        cache_write_tokens (int): Input tokens written to the provider's cache.
        known_usd (Decimal): Estimated cost of the priced responses.
        unpriced_responses (int): Responses without a cost estimate.
        retries (int): Provider retries (rate limits, transient errors).
        context_overflowed (bool): Whether the conversation outgrew the model's
            context window.
        errors (list[str]): Every `error` event's message, in order.
        proxied_calls (int): On-demand `mcp_call` calls. Each also counts in
            ``tool_calls`` under the tool it resolved to, or as `mcp_call` when
            the name it gave matched no catalog tool.
        proxied_errors (int): `mcp_call` calls that failed for any reason: Wisp's
            pre-check, an unknown name, or the server rejecting them. The measure
            of whether proxied calls are harder to get right than direct ones.
        proxied_argument_errors (int): Proxied calls classified as invalid arguments.
        mcp_attempts (int): Observed MCP results, including recorded nested calls.
        mcp_errors (int): Failed MCP attempts, including denials.
        mcp_denials (int): Failed MCP attempts blocked by policy or approval.
        mcp_unknown_tools (int): MCP attempts targeting unavailable tools.
        mcp_argument_errors (int): MCP attempts classified as invalid arguments.
        mcp_repeated_argument_errors (int): Rejections of identical arguments for
            the same resolved target since a reset or a different outcome.
        scripts (int): `codemode` calls. Each counts once in ``tool_calls``, however
            many calls its script made.
        failed_scripts (int): `codemode` calls that failed: a script that did not
            type-check, raised, or hit a limit.
        script_failures (Counter[str]): Those failures by reason, as
            `script_failure_reason` names them. They add up to ``failed_scripts``.
        nested_calls (int): Tool calls the scripts that finished made.
        failed_script_calls (int): Tool calls the failed scripts made before they
            failed, counted from their `tool.nested.started` events. With
            ``nested_calls`` it gives the share of script calls a retry repeats.
    """

    setup: RunSetup | None = None
    outcome: RunOutcome | None = None
    turns: int | None = None
    tool_calls: Counter[str] = field(default_factory=Counter)
    tool_errors: Counter[str] = field(default_factory=Counter)
    commands: list[str] = field(default_factory=list)
    shell_exits: int = 0
    shell_timeouts: int = 0
    nonzero_exits: int = 0
    unclassified_exits: int = 0
    empty_searches: int = 0
    environment_exits: int = 0
    transport_exits: int = 0
    verification_exits: int = 0
    successful_reruns: int = 0
    repeated_failures: int = 0
    skill_reuses: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    known_usd: Decimal = Decimal(0)
    unpriced_responses: int = 0
    retries: int = 0
    context_overflowed: bool = False
    errors: list[str] = field(default_factory=list)
    proxied_calls: int = 0
    proxied_errors: int = 0
    proxied_argument_errors: int = 0
    mcp_attempts: int = 0
    mcp_errors: int = 0
    mcp_denials: int = 0
    mcp_unknown_tools: int = 0
    mcp_argument_errors: int = 0
    mcp_repeated_argument_errors: int = 0
    scripts: int = 0
    failed_scripts: int = 0
    script_failures: Counter[str] = field(default_factory=Counter)
    nested_calls: int = 0
    failed_script_calls: int = 0
    model_requests: int = 0
    tool_rounds: int = 0

    @property
    def last_error(self) -> str | None:
        return self.errors[-1] if self.errors else None

    def reruns(self, fragment: str | None = None) -> int:
        """Count `bash` commands repeated within the run.

        Args:
            fragment (str | None): Count only commands containing this text.

        Returns:
            int: Runs of a command beyond its first.
        """

        counts = Counter(
            command for command in self.commands if fragment is None or fragment in command
        )
        return sum(count - 1 for count in counts.values())


def parse_events(lines: Iterable[str]) -> list[KnownWispEvent]:
    """Parse JSON event lines, skipping blank ones.

    Raises:
        ValueError: When a line is not a valid Wisp event. Runner and Wisp are
            the same release, so this means the output is corrupt.
    """

    return [wisp_event_from_json(line) for line in lines if line.strip()]


def measure(events: Iterable[KnownWispEvent]) -> RunMetrics:
    """Summarize a run's events into `RunMetrics`."""

    metrics = RunMetrics()
    # Calls made so far, by the script or subagent call that made them.
    nested_by_parent: Counter[str] = Counter()
    mcp_rejections: set[tuple[str, str]] = set()
    pending_reruns: set[str] = set()
    counted_exits: set[str] = set()
    counted_timeouts: set[str] = set()
    calls: dict[str, ToolExecutionStarted] = {}
    failures: dict[tuple[str, str], str | int] = {}
    for event in events:
        if isinstance(event, AgentStarted | QueueMessageInjected) or (
            isinstance(event, CompactionCompleted) and event.outcome == "completed"
        ):
            calls.clear()
            failures.clear()
            mcp_rejections.clear()
            pending_reruns.clear()
        if isinstance(event, ToolExecutionStarted):
            calls[event.call_id] = event
        elif isinstance(event, ToolResultReady):
            started = calls.pop(event.call_id, None)
            arguments = started.arguments if started and started.name == event.name else None
            _record_mcp(metrics, event, arguments, mcp_rejections)
            for child in event.nested_calls:
                _record_mcp(metrics, child, child.arguments, mcp_rejections)
            if started is not None and started.name == event.name:
                metrics.repeated_failures += _repeated_failure(started, event, failures)
                if event.name == "bash":
                    metrics.successful_reruns += _successful_rerun(started, event, pending_reruns)
            if (
                event.name == "skill"
                and not event.is_error
                and event.summary == SKILL_REUSE_SUMMARY
            ):
                metrics.skill_reuses += 1
        # A command can exit nonzero even when the tool executed correctly. Don't
        # conflate that with a tool failure or infer status from untrusted stdout.
        if isinstance(event, ToolResultReady) and event.name == "bash":
            if event.exit_code is not None and _first_observation(event, counted_exits):
                metrics.shell_exits += 1
                metrics.nonzero_exits += event.exit_code != 0
                outcome = result_outcome(event)
                metrics.unclassified_exits += event.exit_code != 0 and outcome is None
                metrics.empty_searches += outcome is ShellOutcome.EMPTY
                metrics.environment_exits += outcome is ShellOutcome.SETUP
                metrics.transport_exits += outcome in (ShellOutcome.REMOTE, ShellOutcome.LIMIT)
                metrics.verification_exits += outcome is ShellOutcome.CHECK
            timed_out = event.failure_code == "timeout" or event.process_state == "timed_out"
            if timed_out and _first_observation(event, counted_timeouts):
                metrics.shell_timeouts += 1
        if isinstance(event, AgentStarted):
            metrics.setup = event.setup
        elif isinstance(event, AgentCompleted):
            metrics.outcome = event.outcome
            metrics.turns = event.turns
        elif isinstance(event, ToolExecutionStarted):
            # A proxied call counts under the tool it ran, so modes compare like with like.
            metrics.tool_calls[event.target or event.name] += 1
            metrics.proxied_calls += event.name == MCP_CALL
            metrics.scripts += event.name == CODEMODE
            command = event.arguments.get("command")
            if event.name == "bash" and isinstance(command, str):
                metrics.commands.append(command)
        elif isinstance(event, ToolResultReady) and event.is_error:
            metrics.tool_errors[event.failure_code or "unknown"] += 1
            metrics.proxied_errors += event.name == MCP_CALL
            metrics.proxied_argument_errors += (
                event.name == MCP_CALL and event.failure_code == "invalid_arguments"
            )
            if event.name == CODEMODE:
                metrics.failed_scripts += 1
                metrics.script_failures[script_failure_reason(event)] += 1
                metrics.failed_script_calls += nested_by_parent[event.call_id]
        elif isinstance(event, ToolNestedCallStarted):
            nested_by_parent[event.parent_call_id] += 1
        elif isinstance(event, ToolExecutionEnded) and event.name == CODEMODE:
            match = _NESTED_CALLS.match(event.summary or "")
            metrics.nested_calls += int(match.group(1)) if match else 0
        elif isinstance(event, MessageCompleted):
            _add_usage(metrics, event)
            if event.role == "assistant" and event.finish_reason in (
                "stop",
                "tool_calls",
                "length",
            ):
                metrics.model_requests += 1
                metrics.tool_rounds += bool(event.tool_calls)
        elif isinstance(event, CompactionCompleted):
            # Compaction summarizes the conversation with its own paid request.
            _add_usage(metrics, event)
        elif isinstance(event, ProviderRetrying):
            metrics.retries += 1
        elif isinstance(event, ContextOverflow):
            metrics.context_overflowed = True
        elif isinstance(event, ErrorEvent):
            metrics.errors.append(event.message)
    return metrics


def _record_mcp(
    metrics: RunMetrics,
    result: ToolResultReady | NestedToolCall,
    arguments: Mapping[str, object] | None,
    rejected: set[tuple[str, str]],
) -> None:
    """Count only final observations and compare resolved arguments in memory."""

    if result.name != MCP_CALL and not result.name.startswith("mcp__"):
        return
    metrics.mcp_attempts += 1
    metrics.mcp_errors += result.is_error
    metrics.mcp_denials += result.failure_code in ("policy_denied", "approval_denied")
    metrics.mcp_unknown_tools += result.failure_code == "unknown_tool"
    invalid = result.failure_code == "invalid_arguments"
    metrics.mcp_argument_errors += invalid
    if arguments is None:
        return
    if result.name == MCP_CALL:
        if not result.target or "arguments" not in arguments:
            return
        key = (result.target, json.dumps(arguments["arguments"], sort_keys=True))
    else:
        key = (result.name, json.dumps(arguments, sort_keys=True))
    if invalid:
        metrics.mcp_repeated_argument_errors += key in rejected
        rejected.add(key)
    else:
        rejected.discard(key)


def _first_observation(result: ToolResultReady, counted: set[str]) -> bool:
    """Count a managed process once per metric and each foreground result separately."""
    if result.process_id is None:
        return True
    if result.process_id in counted:
        return False
    counted.add(result.process_id)
    return True


def _successful_rerun(
    started: ToolExecutionStarted, result: ToolResultReady, pending: set[str]
) -> bool:
    """Pair an observed nonzero foreground exit with its next identical clean run."""
    args = started.arguments
    if args.get("operation", "run") != "run" or not isinstance(args.get("command"), str):
        return False
    key = json.dumps(args, sort_keys=True)
    prior = key in pending
    pending.discard(key)
    if (
        result.process_id is not None
        or result.is_error
        or result.exit_code is None
        or result.process_state is not None
        or result.summary == ShellOutcome.EMPTY
    ):
        return False
    if result.exit_code != 0:
        pending.add(key)
        return False
    return prior and result.summary is None


def _repeated_failure(
    started: ToolExecutionStarted,
    result: ToolResultReady,
    failures: dict[tuple[str, str], str | int],
) -> bool:
    """Count matching outcomes independently of whether Wisp offered a hint."""
    reason: int | str | None
    if result.name == "bash":
        if result.process_id is not None or started.arguments.get("operation", "run") != "run":
            return False
        reason = result.exit_code if result.exit_code in (126, 127) else None
    elif result.name in {"read", "grep", "ls", "find", "edit"}:
        reason = (
            result.failure_code
            if result.failure_code
            in {"not_found", "stale_input", "invalid_pattern", "invalid_arguments"}
            else None
        )
    else:
        return False
    key = (result.name, json.dumps(started.arguments, sort_keys=True))
    prior = failures.pop(key, None)
    if reason is None:
        return False
    failures[key] = reason
    return prior == reason


def script_failure_reason(result: ToolResultReady) -> str:
    """Name why a `codemode` call failed, without quoting its error text.

    The reason is safe to commit in a baseline: it comes from a fixed vocabulary,
    while the error text can hold paths under the folder a run was made in.

    Args:
        result (ToolResultReady): The failed `codemode` result.

    Returns:
        str: The failure kind the script result names (`syntax`, `type`, `runtime`,
        `limit`, `timeout` or `unavailable`). A `type` failure adds the type
        checker's first diagnostic code and a `runtime` one the exception's class,
        as in `type: unresolved-reference` and `runtime: ValueError`. A call refused
        before any script ran gives its `failure_code`, or `unknown` without one.
    """

    # Monty qualifies this exception. Never include arbitrary module names or messages.
    if result.output.startswith("Script failed (runtime): json.JSONDecodeError:"):
        return "runtime: JSONDecodeError"
    if result.output.startswith(
        (
            "Script failed (runtime): ValueError: State values must be at most ",
            "Script failed (runtime): ValueError: State must be at most ",
            "Script failed (runtime): ValueError: State must contain at most ",
        )
    ):
        return "runtime: state_quota"
    match = _SCRIPT_FAILED.match(result.output)
    if match is None:
        return result.failure_code or "unknown"
    kind, diagnostic, exception = match.groups()
    detail = diagnostic if kind == "type" else exception if kind == "runtime" else None
    return f"{kind}: {detail}" if detail else kind


def _add_usage(metrics: RunMetrics, event: MessageCompleted | CompactionCompleted) -> None:
    if event.usage is not None:
        metrics.input_tokens += event.usage.input_tokens
        metrics.output_tokens += event.usage.output_tokens
        metrics.cache_read_tokens += event.usage.cache_read_input_tokens or 0
        metrics.cache_write_tokens += event.usage.cache_write_input_tokens or 0
    if event.cost is not None and event.cost.estimated_usd is not None:
        metrics.known_usd += event.cost.estimated_usd
    elif event.usage is not None:
        metrics.unpriced_responses += 1
