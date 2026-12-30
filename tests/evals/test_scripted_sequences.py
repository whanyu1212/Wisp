"""The scripted layer of the tool-use evals: fixed tool-call sequences on real tools.

The live suite (`evals/tool_use/`) measures what models do with Wisp's tools; these
tests pin the tool behavior those measurements rely on, with a scripted model, so
they run in CI, in well under a second together. Each script plays one recovery
path the live tasks exercise: reading output a result cut, retrying an edit that
failed, and finding and calling an MCP tool. A script step may read the previous
tool result, as a model would.
"""

from __future__ import annotations

import itertools
import re
import shlex
import sys
from collections.abc import AsyncIterator, Callable, Sequence
from dataclasses import dataclass
from pathlib import Path

import anyio
import pytest
from typing_extensions import TypeAliasType

from evals.tool_use.metrics import measure, parse_events
from evals.tool_use.runner import mcp_settings, mcp_tool_names
from evals.tool_use.servers.catalogs import REORDER_POINT, REORDER_SKU
from evals.tool_use.task_definitions import select_tasks
from tests.agent.loop.support import tool_call_stream
from wisp.coding.session import CodingSession
from wisp.config.settings import WispSettings
from wisp.events import AgentCompleted, ToolApprovalRequested, ToolResultReady, WispEvent
from wisp.messages import Message
from wisp.providers.base import ToolCallResult, ToolSpec
from wisp.providers.events import (
    ProviderEvent,
    ProviderResponseCompleted,
    ProviderResponseStarted,
    ToolCall,
)
from wisp.runtime.extensions import build_runtime
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.context import ToolContext
from wisp.tools.seen_files import SeenFiles
from wisp.tools.selection import select_tools

_CALL_NUMBERS = itertools.count(1)


@dataclass(frozen=True, slots=True)
class _Request:
    """What the scripted model sees before it answers: the tools and the last result."""

    tools: tuple[ToolSpec, ...]
    last_result: str


_Step = TypeAliasType("_Step", Callable[[_Request], Sequence[ProviderEvent]])


class _ScriptedModel:
    """Answers each request with the next step, which may read the last tool result."""

    name = "scripted"
    default_model: str | None = "scripted"
    supports_continuation_messages = True
    supports_context_rebase = True

    def __init__(self, steps: Sequence[_Step]) -> None:
        self._steps = list(steps)

    async def stream(
        self,
        messages: Sequence[Message],
        *,
        model: str | None = None,
        tools: Sequence[ToolSpec] = (),
        tool_results: Sequence[ToolCallResult] = (),
        extra_messages: Sequence[Message] = (),
        previous_response_id: str | None = None,
        effort: str | None = None,
        prompt_cache_key: str | None = None,
    ) -> AsyncIterator[ProviderEvent]:
        assert self._steps, "the script ran out of steps"
        last = tool_results[-1].output if tool_results else ""
        for event in self._steps.pop(0)(_Request(tools=tuple(tools), last_result=last)):
            await anyio.sleep(0)
            yield event


def _call(name: str, **arguments: object) -> _Step:
    return lambda _request: _tool_call(name, arguments)


def _tool_call(name: str, arguments: dict[str, object]) -> list[ProviderEvent]:
    call_id = f"call-{next(_CALL_NUMBERS)}"
    return tool_call_stream(ToolCall(call_id=call_id, name=name, arguments=arguments))


def _answer(text: str) -> _Step:
    return lambda _request: [
        ProviderResponseStarted(model="scripted"),
        ProviderResponseCompleted(content=text),
    ]


async def _run(
    tmp_path: Path,
    steps: Sequence[_Step],
    *,
    tools: Sequence[str],
    settings: dict[str, object],
    approval: ToolApprovalPolicy | None = None,
) -> list[WispEvent]:
    user_settings = WispSettings.model_validate(settings)
    runtime = await build_runtime(mcp_servers=user_settings.mcp_servers or ())
    try:
        session = CodingSession(
            provider=_ScriptedModel(steps),
            sessions=JsonlSessionStore(tmp_path / "sessions"),
            tool_registry=select_tools(runtime.tools, allowed_tools=tuple(tools)),
            tool_context=ToolContext(cwd=tmp_path, seen_files=SeenFiles()),
            tool_approval_policy=approval or ToolApprovalPolicy.approve_all(),
            mcp_tool_exposure=user_settings.mcp_tool_exposure or "direct",
            codemode=user_settings.codemode,
        )
        return [event async for event in session.run("go")]
    finally:
        await runtime.aclose()


def _results(events: Sequence[WispEvent]) -> list[ToolResultReady]:
    return [event for event in events if isinstance(event, ToolResultReady)]


def _outcome(events: Sequence[WispEvent]) -> str:
    (completed,) = [event for event in events if isinstance(event, AgentCompleted)]
    return completed.outcome


@pytest.mark.process
def test_cut_output_read_back(tmp_path: Path) -> None:
    code = (
        "print('error: first failure')\n"
        "for n in range(1, 5001):\n"
        "    print('MISMATCH account 4810' if n == 2500 else f'ok {n}')"
    )

    def read_middle(request: _Request) -> list[ProviderEvent]:
        (output_id,) = re.findall(r"stdout output_id=([0-9a-f]+)", request.last_result)
        return _tool_call("read_output", {"output_id": output_id, "offset": 2501, "limit": 1})

    steps = [
        _call("bash", command=f"{shlex.quote(sys.executable)} -c {shlex.quote(code)}"),
        read_middle,
        _answer("Account 4810 is the mismatch."),
    ]

    events = anyio.run(lambda: _run(tmp_path, steps, tools=["bash"], settings={}))

    bash, read_output = _results(events)
    assert bash.truncated and "error: first failure" in bash.output
    assert "MISMATCH" not in bash.output
    assert "MISMATCH account 4810" in read_output.output and not read_output.is_error
    assert _outcome(events) == "completed"


@pytest.mark.process
def test_shell_recovery_keeps_status_and_avoids_a_guessed_path(tmp_path: Path) -> None:
    (tmp_path / "actual").mkdir()
    (tmp_path / "actual" / "notes.txt").write_text("ready\n")
    steps = [
        _call("bash", command="cat notes.txt; printf done"),
        _call("find", pattern="notes.txt", max_results=10),
        _call("read", path="actual/notes.txt"),
        _call("bash", command="grep absent actual/notes.txt"),
        _call("bash", command="exit 124"),
        _answer("Found notes. No match. The last command exited 124."),
    ]
    events = anyio.run(lambda: _run(tmp_path, steps, tools=["bash", "find", "read"], settings={}))
    masked, found, read, empty, exited = _results(events)
    assert masked.exit_code == 0 and "earlier step" in masked.output
    assert "actual/notes.txt" in found.output and "ready" in read.output
    assert empty.exit_code == 1 and "no matches" in empty.output
    assert exited.exit_code == 124 and "timed out" not in exited.output
    assert not any(result.is_error for result in _results(events))
    assert _outcome(events) == "completed"


def test_protected_read_reports_policy_and_allows_example(tmp_path: Path) -> None:
    (tmp_path / ".env").write_text("private fixture")
    (tmp_path / ".env.example").write_text("public example")
    steps = [
        _call("read", path=".env"),
        _call("read", path=".env.example"),
        _answer("Used the example."),
    ]
    events = anyio.run(lambda: _run(tmp_path, steps, tools=["read"], settings={}))
    denied, example = _results(events)
    assert denied.is_error and denied.failure_code == "policy_denied"
    assert not denied.retryable and denied.recovery_hint
    assert denied.recovery_hint in denied.output and "private fixture" not in denied.output
    assert not example.is_error and "public example" in example.output


def test_failed_edit_recovers(tmp_path: Path) -> None:
    handlers = tmp_path / "handlers.py"
    handlers.write_text(
        "def handle_login(request):\n    return send(request, timeout=30)\n\n\n"
        "def handle_refund(request):\n    return send(request, timeout=30)\n",
        encoding="utf-8",
    )
    unique = "handle_refund(request):\n    return send(request, timeout=30)"
    steps = [
        _call("read", path="handlers.py"),
        _call(
            "edit", path="handlers.py", edits=[{"oldText": "timeout=30", "newText": "timeout=90"}]
        ),
        _call(
            "edit",
            path="handlers.py",
            edits=[{"oldText": unique, "newText": unique.replace("=30", "=90")}],
        ),
        _answer("Raised the refund timeout."),
    ]

    events = anyio.run(lambda: _run(tmp_path, steps, tools=["read", "edit"], settings={}))

    _read, ambiguous, fixed = _results(events)
    assert (ambiguous.is_error, ambiguous.failure_code, ambiguous.retryable) == (
        True,
        "invalid_arguments",
        True,
    )
    assert ambiguous.recovery_hint is not None and "unique" in ambiguous.recovery_hint
    assert "lines 2, 6" in ambiguous.recovery_hint
    assert not fixed.is_error
    text = handlers.read_text(encoding="utf-8")
    assert text.count("timeout=30") == 1 and text.endswith("timeout=90)\n")
    assert _outcome(events) == "completed"


def test_read_bounds_recovery_uses_the_reported_file_length(tmp_path: Path) -> None:
    (tmp_path / "short.py").write_text("value = 1\n")
    steps = [
        _call("read", path="short.py", offset=800),
        _call("read", path="short.py", offset=1, limit=1),
        _answer("The current file has one line."),
    ]
    events = anyio.run(lambda: _run(tmp_path, steps, tools=["read"], settings={}))
    rejected, recovered = _results(events)
    assert rejected.failure_code == "invalid_arguments"
    assert rejected.recovery_hint == "Use an offset from 1 to 1."
    assert not recovered.is_error and recovered.output.startswith("value = 1")


@pytest.mark.process
def test_formatter_requires_a_new_read_before_editing(tmp_path: Path) -> None:
    (tmp_path / "worker.py").write_text("value = 1\n")
    code = "from pathlib import Path; Path('worker.py').write_text('value = (1)\\n')"
    edit = {"oldText": "value = (1)", "newText": "value = (3)"}
    steps = [
        _call("read", path="worker.py"),
        _call("bash", command=f"{shlex.quote(sys.executable)} -c {shlex.quote(code)}"),
        _call("edit", path="worker.py", edits=[edit]),
        _call("read", path="worker.py"),
        _call("edit", path="worker.py", edits=[edit]),
        _answer("Updated the formatted file."),
    ]
    events = anyio.run(lambda: _run(tmp_path, steps, tools=["read", "bash", "edit"], settings={}))
    _read, formatted, rejected, _reread, fixed = _results(events)
    assert formatted.exit_code == 0
    assert rejected.is_error and rejected.failure_code == "stale_input"
    assert rejected.recovery_hint is not None and "Read the file again" in rejected.recovery_hint
    assert not fixed.is_error
    assert (tmp_path / "worker.py").read_text() == "value = (3)\n"


@pytest.mark.parametrize("fails", [False, True], ids=["success", "partial-failure"])
def test_script_output_read_back(tmp_path: Path, fails: bool) -> None:
    pytest.importorskip("pydantic_monty")
    code = "for n in range(5000):\n    print('MISMATCH account 4810' if n == 2500 else f'ok {n}')\n"
    if fails:
        code += "raise ValueError('report stopped')\n"

    def read_middle(request: _Request) -> list[ProviderEvent]:
        (output_id,) = re.findall(r"output_id=([0-9a-f]+)", request.last_result)
        assert "MISMATCH" not in request.last_result
        return _tool_call("read_output", {"output_id": output_id, "offset": 2501, "limit": 1})

    steps = [_call("codemode", code=code), read_middle, _answer("Account 4810.")]
    events = anyio.run(
        lambda: _run(tmp_path, steps, tools=["read_output"], settings={"codemode": True})
    )
    script, recovered = _results(events)
    assert script.is_error is fails
    assert "MISMATCH account 4810" in recovered.output and not recovered.is_error
    assert _outcome(events) == "completed"


@pytest.mark.process
def test_mcp_tool_found_and_called(tmp_path: Path) -> None:
    task = next(task for task in select_tasks(tags=["mcp"]) if task.id == "mcp-pick-tool")
    offered: list[str] = []

    def call_policy(request: _Request) -> list[ProviderEvent]:
        offered.extend(spec.name for spec in request.tools)
        name = next(name for name in offered if name.endswith("__get_reorder_policy"))
        return _tool_call(name, {"sku": REORDER_SKU, "warehouse": "Lisbon"})

    steps = [call_policy, _answer(str(REORDER_POINT))]
    # Off, as the runner writes it for a run without codemode: unset, a read-only MCP
    # tool would add the codemode tool beside it.
    settings = {**mcp_settings(task, sys.executable), "codemode": False}

    events = anyio.run(
        lambda: _run(
            tmp_path, steps, tools=["mcp__inventory__get_reorder_policy"], settings=settings
        )
    )

    (policy,) = _results(events)
    assert offered == ["mcp__inventory__get_reorder_policy"]
    assert f"reorder point {REORDER_POINT} units" in policy.output and not policy.is_error
    assert _outcome(events) == "completed"


@pytest.mark.process
@pytest.mark.parametrize("granted", [False, True], ids=["denied", "granted"])
def test_proxied_call_needs_target_approval(tmp_path: Path, granted: bool) -> None:
    # The synthetic servers mark every tool read-only, so the live evals never ask
    # for approval; here the target is a command tool, as real MCP tools default to.
    task = next(task for task in select_tasks(tags=["mcp"]) if task.id == "mcp-similar-servers")
    settings = mcp_settings(task, sys.executable, "on_demand")
    servers = settings["mcp_servers"]
    assert isinstance(servers, dict)
    servers["billing"]["tool_safety"]["get_invoice"] = "command"
    target = "mcp__billing__get_invoice"
    steps = [
        lambda _request: _tool_call(
            "mcp_call", {"name": target, "arguments": {"invoice_id": "INV-2207"}}
        ),
        _answer("done"),
    ]
    approval = (
        ToolApprovalPolicy.approve_tool_names({target})
        if granted
        else ToolApprovalPolicy.require_approval()
    )

    events = anyio.run(
        lambda: _run(tmp_path, steps, tools=[target], settings=settings, approval=approval)
    )

    requests = [event for event in events if isinstance(event, ToolApprovalRequested)]
    (result,) = _results(events)
    assert result.target == target
    if granted:
        assert not requests and "1880.40" in result.output
    else:
        assert [(event.target, event.safety) for event in requests] == [(target, "command")]
        assert result.failure_code == "approval_denied"


def test_oversized_edit_reports_limit_without_changing_file(tmp_path: Path) -> None:
    from wisp.tools.files.operations import _MAX_EDIT_BYTES

    path = tmp_path / "large.txt"
    with path.open("wb") as target:
        target.write(b"first\n")
        target.truncate(_MAX_EDIT_BYTES + 1)
    steps = [
        _call("read", path=path.name, limit=1),
        _call("edit", path=path.name, edits=[{"oldText": "first", "newText": "second"}]),
        _answer("The file exceeds the editing limit."),
    ]
    events = anyio.run(lambda: _run(tmp_path, steps, tools=["read", "edit"], settings={}))
    read, edit = _results(events)
    assert not read.is_error
    assert edit.is_error and not edit.retryable
    assert edit.failure_code == "resource_limit"
    assert edit.recovery_hint and edit.recovery_hint in edit.output
    assert str(_MAX_EDIT_BYTES) in edit.output
    with path.open("rb") as source:
        assert source.readline() == b"first\n"


@pytest.mark.process
@pytest.mark.parametrize("operator", ["$nin", "$eq", "$neq"])
def test_gem_schema_recovery_and_proxy(tmp_path: Path, operator: str) -> None:
    pytest.importorskip("pydantic_monty")
    (task,) = select_tasks(ids=["mcp-issue-parent"])
    code = """await mcp__tracker__DescribeEntityTypes(types=["Issue"])
selection: dict[str,object] = {"id":True, "parentIssue":{"select":{"id":True}}}
bad = await result__mcp__tracker__ListIssues(
    filter={"statusType":{"OPERATOR":["canceled"]}}, select=selection)
assert bad["failure_code"] == "invalid_arguments", bad["error"]
assert "$not to exclude" in bad["recovery_hint"]
rows = await mcp__tracker__ListIssues(filter={"statusType":{"$not":"canceled"}},select=selection)
parent = rows["issues"][0]["parentIssue"]["id"]
await mcp_call(name="mcp__tracker__retrieve-issue",arguments={"id":parent})""".replace(
        "OPERATOR", operator
    )
    steps = [_call("codemode", code=code), _answer("Done")]
    settings = mcp_settings(task, sys.executable, results="structured")
    settings["codemode"] = True
    events = anyio.run(lambda: _run(tmp_path, steps, tools=mcp_tool_names(task), settings=settings))
    (result,) = _results(events)
    assert not result.is_error and "GEM-842" in result.output, result.output
    metrics = measure(parse_events(e.model_dump_json() for e in events))
    assert (
        metrics.mcp_attempts,
        metrics.mcp_argument_errors,
        metrics.mcp_repeated_argument_errors,
    ) == (4, 1, 0)
    assert not metrics.mcp_denials and not metrics.mcp_unknown_tools


@pytest.mark.process
def test_tracker_text_reports_invalid_requests(tmp_path: Path) -> None:
    (task,) = select_tasks(ids=["mcp-issue-parent"])
    steps = [
        _call("mcp__tracker__DescribeEntityTypes", types=["Project"]),
        _call("mcp__tracker__ListIssues", filter={"id": "unknown"}, select={"id": True}),
        _answer("Done"),
    ]
    events = anyio.run(
        lambda: _run(
            tmp_path, steps, tools=mcp_tool_names(task), settings=mcp_settings(task, sys.executable)
        )
    )
    schema, listed = _results(events)
    assert schema.is_error
    assert listed.failure_code == "invalid_arguments" and "filter.id" in (
        listed.recovery_hint or ""
    )
