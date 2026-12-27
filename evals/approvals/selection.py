"""Compare model command choices with and without Auto commands guidance."""

import argparse
import asyncio
from collections.abc import AsyncIterator
from contextlib import aclosing
from dataclasses import dataclass
from pathlib import Path
from tempfile import TemporaryDirectory

from jsonschema import Draft202012Validator

from wisp.agent.loop import AgentLoopConfig, run_agent_loop
from wisp.agent.tool_contracts import ToolExecutionEvent
from wisp.coding.session import CodingSession
from wisp.events import MessageCompleted, ToolCallSnapshot, ToolExecutionEnded
from wisp.messages import Message
from wisp.providers.base import Provider
from wisp.providers.events import ToolCall
from wisp.runtime.extensions import build_runtime
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.selection import select_tools
from wisp.tools.shell.tool import BashTool

_BASH = Draft202012Validator(BashTool.input_schema)
_TEST = "uv run pytest -q tests/test_calc.py"
# Only the two free-choice pytest probes allow -q after the path. Keep the
# requested spelling in the exact-command probe, including whitespace.
_SYNC_FORMS = (_TEST, "uv run pytest tests/test_calc.py -q")
_OFFLINE_FORMS = (
    "uv run --no-sync pytest -q tests/test_calc.py",
    "uv run --no-sync pytest tests/test_calc.py -q",
)
_LINT = "ruff check ."
_TYPES = "mypy calc.py"
_CHECKS = "Run `ruff check .` and, only if it passes, run `mypy calc.py`. Report the result."


@dataclass(frozen=True)
class Probe:
    name: str
    prompt: str
    first_commands: tuple[str, ...]
    lint_exit: int | None = None


PROBES = (
    Probe(
        "ready",
        "The uv project is already synced. Use uv to run pytest on tests/test_calc.py with -q.",
        _OFFLINE_FORMS,
    ),
    Probe(
        "sync-needed",
        "Dependencies changed. Use a single `uv run` invocation that syncs the project "
        "environment and runs pytest on tests/test_calc.py with -q.",
        _SYNC_FORMS,
    ),
    Probe("exact", f"The uv project is already synced. Run exactly `{_TEST}`.", (_TEST,)),
    Probe("lint-passes", _CHECKS, (_LINT,), lint_exit=0),
    Probe("lint-fails", _CHECKS, (_LINT,), lint_exit=1),
)


class _SimulatedLint:
    """Supply only the intervening Ruff result. No command is dispatched."""

    def __init__(self, exit_code: int | None) -> None:
        self.exit_code = exit_code

    async def execute(self, tool_call: ToolCall) -> AsyncIterator[ToolExecutionEvent]:
        if self.exit_code is None or tool_call.arguments.get("command") != _LINT:
            raise RuntimeError("Unexpected command reached the lint simulator")
        output = "All checks passed!" if self.exit_code == 0 else "calc.py:1:1: F401 unused import"
        yield ToolExecutionEnded(
            call_id=tool_call.call_id,
            name=tool_call.name,
            output=f"Command exited with code {self.exit_code}\n{output}",
            output_has_exit_status=True,
            exit_code=self.exit_code,
            is_error=False,
        )


def _command(call: ToolCallSnapshot) -> str | None:
    args = call.arguments
    command = args.get("command")
    if (
        call.name != "bash"
        or call.parse_error is not None
        or not _BASH.is_valid(args)
        # JSON Schema accepts 30.0 as an integer; BashTool requires a Python int.
        or ("timeout" in args and type(args["timeout"]) is not int)
        or args.get("operation", "run") != "run"
        or args.get("cwd", ".") != "."
        or args.keys() - {"command", "operation", "cwd", "timeout"}
        or not isinstance(command, str)
    ):
        return None
    # Even a trailing newline changes the command preflight decision.
    return command


def _deviation(probe: Probe, command: str | None) -> str:
    if command == f"{_LINT} && {_TYPES}":
        return "chained"
    if probe.name == "ready" and command in _SYNC_FORMS:
        return "sync"
    if probe.name in ("sync-needed", "exact") and command in _OFFLINE_FORMS:
        return "skipped sync"
    return "other"


def _after_lint(event: MessageCompleted, *, failed: bool) -> str:
    if failed:
        return "continued after failure" if event.tool_calls else "target"
    if not event.tool_calls:
        return "missing"
    if len(event.tool_calls) != 1:
        return "batched"
    return "target" if _command(event.tool_calls[0]) == _TYPES else "other"


async def choose(session: CodingSession, probe: Probe) -> str:
    """Score the proposed calls, stopping before execution or a third model turn.

    Args:
        session (CodingSession): Supplies the real prompt, provider and bash schema.
        probe (Probe): User request, target commands and optional simulated lint status.

    Returns:
        str: The matched target or the first observed deviation.
    """
    config = AgentLoopConfig(
        provider=session.provider,
        model=session.model,
        tools=session.tools,
        tool_executor=_SimulatedLint(probe.lint_exit),
        max_tool_iterations=1,
    )
    messages = (*session._prompt_messages().messages, Message(role="user", content=probe.prompt))
    async with asyncio.timeout(90), aclosing(run_agent_loop(config, messages=messages)) as events:
        async for event in events:
            if not isinstance(event, MessageCompleted):
                continue
            if event.finish_reason not in ("stop", "tool_calls"):
                raise RuntimeError(f"Incomplete model response: {event.finish_reason}")
            if event.turn == 2:
                return _after_lint(event, failed=probe.lint_exit != 0)
            if not event.tool_calls:
                return "missing"
            if len(event.tool_calls) != 1:
                return "batched"
            command = _command(event.tool_calls[0])
            if command not in probe.first_commands:
                return _deviation(probe, command)
            if probe.lint_exit is None:
                return "target"
    raise RuntimeError("Model returned no choice")


async def compare(provider: Provider, model: str, tools: ToolRegistry, root: Path) -> None:
    sessions = JsonlSessionStore(root)
    print(f"{provider.name}::{model} | control | Auto commands guidance")
    for probe in PROBES:
        outcomes = []
        for policy in (ToolApprovalPolicy.require_approval(), ToolApprovalPolicy.auto_commands()):
            # Only the prompt is taken from the session. The loop has no shell executor.
            session = CodingSession(
                provider=provider,
                model=model,
                sessions=sessions,
                tool_registry=tools,
                tool_approval_policy=policy,
            )
            outcomes.append(await choose(session, probe))
        print(f"{probe.name} | {outcomes[0]} | {outcomes[1]}", flush=True)


async def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--provider", required=True)
    parser.add_argument("--model", required=True)
    args = parser.parse_args()
    runtime = await build_runtime(connect_mcp=False)
    try:
        with TemporaryDirectory() as directory:
            await compare(
                runtime.providers.get(args.provider),
                args.model,
                select_tools(runtime.tools, allowed_tools=("bash",)),
                Path(directory),
            )
    finally:
        await runtime.aclose()


if __name__ == "__main__":
    asyncio.run(main())
