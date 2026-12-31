"""The experimental codemode tool: scripts reach only what a direct call could.

These drive a real `CodingSession` with fake tools and a scripted model, and the
executor's nested calls directly, with scripts running in monty.
"""

from __future__ import annotations

import itertools
import json
import site
import sys
import sysconfig
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

import anyio
import pytest

from tests.agent.loop.support import tool_call_stream
from wisp.coding.session import CodingSession, codemode_available
from wisp.coding.tool_execution import ConfiguredToolExecutor
from wisp.events import (
    AgentMode,
    CodemodePresentation,
    ToolExecutionEnded,
    ToolExecutionStarted,
    ToolNestedCallEnded,
    ToolNestedCallStarted,
    ToolResultReady,
    WispEvent,
)
from wisp.mcp.config import McpToolExposure
from wisp.mcp.discovery import MCP_CALL, McpCatalog, discovery_tools
from wisp.providers.events import (
    ProviderEvent,
    ProviderResponseCompleted,
    ProviderResponseStarted,
    ToolCall,
)
from wisp.providers.fake import ScriptedProvider
from wisp.runtime.registry import ToolRegistry
from wisp.sessions import MessageSessionEntry
from wisp.sessions.entries import session_entry_from_json
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tool_types import ToolSafety
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.base import (
    ToolArguments,
    ToolExecutionMetadata,
    ToolInputSchema,
    ToolPromptMetadata,
)
from wisp.tools.codemode.calls import (
    CODEMODE,
    SCRIPT_RESULT_LIMITS,
    NestedCallResult,
    ResultLimits,
)
from wisp.tools.codemode.sandbox import ScriptLimits
from wisp.tools.codemode.tool import INCOMPLETE_MARKER, CodemodeTool
from wisp.tools.context import ToolContext
from wisp.tools.policy import ToolPolicy
from wisp.tools.result import ToolError, ToolResult
from wisp.tools.truncation import truncate_text

pytest.importorskip("pydantic_monty")

_SCHEMA: ToolInputSchema = {
    "type": "object",
    "properties": {"table": {"type": "string"}, "limit": {"type": "integer"}},
    "required": ["table"],
}


@dataclass
class _Tool:
    name: str
    safety: ToolSafety = "read"
    description: str = "Query a table."
    input_schema: ToolInputSchema = field(default_factory=lambda: dict(_SCHEMA))
    delay: float = 0.0
    reply: str | None = None
    # An MCP tool's output schema, and the structured result it returns beside text.
    output_schema: dict[str, object] | None = None
    structured: object = None
    confirm_every_call: bool = False
    calls: list[dict[str, object]] = field(default_factory=list)
    running: int = 0
    most_running: int = 0

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        self.calls.append(dict(arguments))
        self.running += 1
        self.most_running = max(self.most_running, self.running)
        try:
            await anyio.sleep(self.delay)
        finally:
            self.running -= 1
        return ToolResult(
            text=self.reply or f"{self.name}:{arguments.get('table')}",
            structured=self.structured,
        )


@dataclass
class _McpTool(_Tool):
    """A tool from MCP server `db`, which on-demand exposure finds in the catalog."""

    server_name: str = "db"

    @property
    def remote_name(self) -> str:
        return self.name.rsplit("__", 1)[-1]


@dataclass
class _Tools:
    query: _Tool = field(default_factory=lambda: _McpTool("mcp__db__query"))
    drop: _Tool = field(default_factory=lambda: _McpTool("mcp__db__drop", safety="command"))
    lookup: _Tool = field(default_factory=lambda: _Tool("lookup"))

    def registry(self) -> ToolRegistry:
        registry = ToolRegistry()
        registry.register(self.query)
        registry.register(self.drop)
        registry.register(self.lookup, execution=ToolExecutionMetadata(parallel_safe=True))
        return registry


def _script(code: str) -> list[ProviderEvent]:
    return tool_call_stream(
        ToolCall(call_id="call-script", name=CODEMODE, arguments={"code": code})
    )


def _done() -> list[ProviderEvent]:
    return [ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]


def _run(
    tmp_path: Path,
    tools: _Tools,
    streams: Sequence[list[ProviderEvent]],
    *,
    codemode: bool | None = True,
    presentation: CodemodePresentation = "direct_and_codemode",
    mode: AgentMode = "build",
    exposure: McpToolExposure = "direct",
    timeline: list[WispEvent] | None = None,
    policy: ToolPolicy | None = None,
) -> tuple[list[WispEvent], ScriptedProvider]:
    provider = ScriptedProvider([*streams, _done()])
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=policy or ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.require_approval(),
        mcp_tool_exposure=exposure,
        codemode=codemode,
        codemode_presentation=presentation,
        mode=mode,
    )

    async def live(event: WispEvent) -> None:
        if timeline is not None:
            timeline.append(event)

    async def collect() -> list[WispEvent]:
        events = []
        async for event in session.run("go", live_event_sink=live):
            events.append(event)
            if timeline is not None:
                timeline.append(event)
        return events

    return anyio.run(collect), provider


def _result(events: Sequence[WispEvent]) -> ToolResultReady:
    (result,) = [event for event in events if isinstance(event, ToolResultReady)]
    return result


@pytest.mark.parametrize("enabled", [True, False], ids=["on", "off"])
def test_offered_only_when_on(tmp_path: Path, enabled: bool) -> None:
    _, provider = _run(tmp_path, _Tools(), [], codemode=enabled)

    offered = {tool.name: tool for tool in provider.calls[0].tools}
    assert (CODEMODE in offered) is enabled
    if enabled:
        description = offered[CODEMODE].description
        # Eligible tools are callable, named but not re-declared: the model
        # already has each one's schema as a direct tool.
        assert "tool_search(query=...)" in description
        assert "tool_describe(name=...)" in description
        assert "mcp__db__query" not in description
        assert "async def" not in description


@pytest.mark.parametrize(
    ("codemode", "exposure", "offered"),
    [
        (None, "on_demand", True),
        (None, "direct", True),
        # The default exposure keeps a small catalog direct, which offers it too.
        (None, "auto", True),
        (False, "on_demand", False),
        (True, "direct", True),
    ],
    ids=["auto-on-demand", "auto-direct", "auto-small-catalog", "off-on-demand", "on-direct"],
)
def test_automatic_with_mcp_tools(
    tmp_path: Path, codemode: bool | None, exposure: McpToolExposure, offered: bool
) -> None:
    """Unset, codemode is offered when a script may call one of the run's MCP tools."""

    _, provider = _run(tmp_path, _Tools(), [], codemode=codemode, exposure=exposure)

    assert (CODEMODE in {tool.name for tool in provider.calls[0].tools}) is offered


@pytest.mark.parametrize(
    ("query", "allowed", "offered"),
    [
        # Only built-in read tools: the evals found no gain there.
        (None, None, False),
        # The script proxy makes both kinds of non-Python names reachable.
        (_McpTool("mcp__db__query-rows"), None, True),
        (_McpTool("mcp__db__query", input_schema={"properties": {"from": {}}}), None, True),
        (_McpTool("mcp__db__query"), {"lookup"}, False),
    ],
    ids=["builtins-only", "uncallable-name", "uncallable-parameter", "policy-removed"],
)
def test_automatic_needs_callable_mcp(
    tmp_path: Path, query: _Tool | None, allowed: set[str] | None, offered: bool
) -> None:
    """Unset, the built-in read tools alone do not offer codemode; set, they do."""

    tools = _Tools()
    registry = ToolRegistry()
    registry.register(tools.lookup)
    if query is not None:
        registry.register(query)
    session = CodingSession(
        provider=ScriptedProvider([_done()]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure="direct",
        **({} if allowed is None else {"tool_policy": ToolPolicy.allow_tool_names(allowed)}),
    )

    assert session.codemode_offered() is offered
    session.codemode = True
    assert session.codemode_offered() is True


def test_older_schema_drafts_scriptable(tmp_path: Path) -> None:
    """A draft-03 schema, with lists in `required`, neither crashes nor blocks codemode."""

    tools = _Tools()
    tools.query.input_schema = {
        "$schema": "http://json-schema.org/draft-03/schema#",
        "properties": {"table": {"type": [{"type": "string"}, "string"]}},
        "required": [["table"], "table"],
    }

    events, provider = _run(tmp_path, tools, [_script("await mcp__db__query(table='a')")])

    assert CODEMODE in {tool.name for tool in provider.calls[0].tools}
    assert not _result(events).is_error


def test_script_fans_out(tmp_path: Path) -> None:
    tools = _Tools()
    code = (
        "import asyncio\n"
        "rows = await asyncio.gather(*[mcp__db__query(table=t) for t in ['a', 'b', 'c']])\n"
        "print(len(rows))\n"
        "[row for row in rows if not row.endswith('b')]"
    )

    events, _ = _run(tmp_path, tools, [_script(code)])

    result = _result(events)
    assert not result.is_error
    assert result.output.splitlines() == [
        "3",
        '["mcp__db__query:a", "mcp__db__query:c"]',
        "[3 tool calls: mcp__db__query ×3]",
    ]
    assert [call["table"] for call in tools.query.calls] == ["a", "b", "c"]
    (ended,) = [event for event in events if isinstance(event, ToolExecutionEnded)]
    assert ended.summary == "codemode: 3 tool calls"


def test_unlisted_tool_unreachable(tmp_path: Path) -> None:
    tools = _Tools()

    events, _ = _run(
        tmp_path,
        tools,
        [_script("await mcp__db__drop(table='users')")],
        policy=ToolPolicy.allow_read_tools(),
    )

    result = _result(events)
    assert result.is_error and "Script failed (type)" in result.output
    assert tools.drop.calls == []


def test_type_error_runs_nothing(tmp_path: Path) -> None:
    tools = _Tools()
    code = "await mcp__db__query(table='a')\nawait mcp__db__query(tabel='b')"

    events, _ = _run(tmp_path, tools, [_script(code)])

    assert "Script failed (type)" in _result(events).output
    assert tools.query.calls == []


def test_failure_reports_calls(tmp_path: Path) -> None:
    tools = _Tools()
    code = "await mcp__db__query(table='a')\nprint('half way')\nraise ValueError('stop here')"

    events, _ = _run(tmp_path, tools, [_script(code)])

    output = _result(events).output
    assert "Script failed (runtime)" in output and "stop here" in output
    assert "half way" in output and "1 tool call: mcp__db__query" in output


def test_no_project_import_during_discovery(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delitem(sys.modules, "pydantic_monty")
    monkeypatch.syspath_prepend(str(tmp_path))
    (tmp_path / "pydantic_monty.py").write_text("raise AssertionError('project code imported')")
    assert not codemode_available()


def test_damaged_client(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delitem(sys.modules, "pydantic_monty")
    monkeypatch.delenv("MONTY_BIN", raising=False)
    monkeypatch.syspath_prepend(str(tmp_path))
    package = tmp_path / "pydantic_monty"
    package.mkdir()
    (package / "__init__.py").write_text("def broken(")
    worker = tmp_path / ("monty.exe" if sys.platform == "win32" else "monty")
    worker.touch(mode=0o700)
    monkeypatch.setattr(sysconfig, "get_path", lambda name, scheme: str(tmp_path))
    assert not codemode_available()


def test_incomplete_client(monkeypatch: pytest.MonkeyPatch) -> None:
    import pydantic_monty

    monkeypatch.delattr(pydantic_monty, "CollectString")
    assert not codemode_available()


def test_user_site_worker(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    import pydantic_monty

    from wisp.tools.codemode.sandbox import worker_path

    monkeypatch.delenv("MONTY_BIN", raising=False)
    monkeypatch.setattr(site, "ENABLE_USER_SITE", True)
    user_scheme = sysconfig.get_preferred_scheme("user")
    lib = tmp_path / "lib"
    scripts = tmp_path / "bin"
    scripts.mkdir()
    binary = scripts / ("monty.exe" if sys.platform == "win32" else "monty")
    binary.touch(mode=0o700)

    def paths(name: str, scheme: str = "") -> str:
        if scheme != user_scheme:
            return str(tmp_path / "env")
        return str(scripts if name == "scripts" else lib)

    monkeypatch.setattr(sysconfig, "get_path", paths)
    monkeypatch.setattr(pydantic_monty.__spec__, "origin", str(lib / "pydantic_monty/__init__.py"))
    assert worker_path() == binary


@pytest.mark.parametrize("binary", ["missing", "not-executable", "relative"])
def test_codemode_requires_worker(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, binary: str
) -> None:
    worker = tmp_path / "monty"
    if binary == "not-executable":
        worker.write_text("")
    monkeypatch.setenv("MONTY_BIN", "./monty" if binary == "relative" else str(worker))
    _, provider = _run(tmp_path, _Tools(), [], presentation="codemode_only")
    names = {spec.name for spec in provider.calls[0].tools}
    assert CODEMODE not in names
    assert "mcp__db__query" in names


@pytest.mark.parametrize(("codemode", "warns"), [(True, True), (None, False)], ids=["on", "auto"])
def test_not_offered_without_monty(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    codemode: bool | None,
    warns: bool,
) -> None:
    """Without the client, codemode is left out; only an explicit choice warns."""

    monkeypatch.setitem(sys.modules, "pydantic_monty", None)

    _, provider = _run(tmp_path, _Tools(), [], codemode=codemode, exposure="on_demand")

    assert CODEMODE not in [tool.name for tool in provider.calls[0].tools]
    assert ("runtime is unavailable" in caplog.text) is warns


@pytest.mark.parametrize(
    ("codemode", "exposure", "mcp_safety", "offered"),
    [
        (True, "direct", "read", True),
        (None, "direct", "read", True),
        (None, "direct", "command", True),
        (None, "on_demand", "read", True),
        (False, "on_demand", "read", False),
        # Command tools are callable too; each child still needs its own approval.
        (None, "on_demand", "command", True),
        (True, "on_demand", "command", True),
    ],
)
def test_offered_matches_the_run(
    tmp_path: Path,
    codemode: bool | None,
    exposure: McpToolExposure,
    mcp_safety: ToolSafety,
    offered: bool,
) -> None:
    """The session predicts, without a run, whether its next run offers codemode."""

    tools = _Tools()
    tools.query.safety = mcp_safety
    provider = ScriptedProvider([_done()])
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure=exposure,
        codemode=codemode,
    )

    predicted = session.codemode_offered()
    scriptable, _ = session.scriptable_mcp_tools()
    if codemode is None:
        # The count a frontend shows must agree with why automatic mode is on or off.
        assert (scriptable > 0) is offered

    async def run() -> None:
        async for _ in session.run("go"):
            pass

    anyio.run(run)
    assert predicted is offered
    assert (CODEMODE in [tool.name for tool in provider.calls[0].tools]) is offered


@pytest.mark.parametrize(
    ("mcp_safety", "mode", "exposure", "counts"),
    [
        ("read", "build", "direct", (2, 2)),
        ("read", "build", "on_demand", (2, 2)),
        ("command", "build", "on_demand", (2, 2)),
        # Plan mode offers no command tool, so only the read-only MCP tool is left.
        ("read", "plan", "direct", (1, 1)),
    ],
    ids=["direct", "on-demand", "commands-scriptable", "plan-mode"],
)
def test_counts_scriptable_mcp_tools(
    tmp_path: Path,
    mcp_safety: ToolSafety,
    mode: AgentMode,
    exposure: McpToolExposure,
    counts: tuple[int, int],
) -> None:
    """The session counts the MCP tools its next run may use, and those callable by scripts."""

    tools = _Tools()
    tools.query.safety = mcp_safety
    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure=exposure,
        mode=mode,
    )

    assert session.scriptable_mcp_tools() == counts


@pytest.mark.parametrize("exposure", ["direct", "auto", "on_demand"])
def test_direct_counts_callable_names(tmp_path: Path, exposure: McpToolExposure) -> None:
    """Every exposure counts the script proxy for the hyphenated server."""

    registry = _Tools().registry()
    registry.register(_McpTool("mcp__docs-site__search"))
    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure=exposure,
    )

    assert session.scriptable_mcp_tools() == (3, 3)


def test_policy_limits_counted_tools(tmp_path: Path) -> None:
    """A tool the policy keeps from the run is not one of its MCP tools."""

    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=_Tools().registry(),
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=ToolPolicy.allow_tool_names({"lookup", "mcp__db__drop"}),
    )

    assert session.scriptable_mcp_tools() == (1, 1)


def test_no_registry_counts_no_mcp_tools(tmp_path: Path) -> None:
    session = CodingSession(
        provider=ScriptedProvider([]), sessions=JsonlSessionStore(tmp_path / "sessions")
    )

    assert session.scriptable_mcp_tools() == (0, 0)


def test_script_blocks_automatic_replay(tmp_path: Path) -> None:
    """A script may already have mutated external state, so never replay it automatically."""

    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=_Tools().registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
    )

    assert session._tool_is_unsafe(CODEMODE)
    assert session._tool_is_unsafe("mcp__db__drop")


def test_on_demand_falls_back_when_a_custom_tool_owns_search(tmp_path: Path) -> None:
    tools = _Tools()
    tools.lookup.name = "tool_search"
    _, provider = _run(tmp_path, tools, [], exposure="on_demand")
    offered = {tool.name for tool in provider.calls[0].tools}
    assert {"mcp_search", "mcp_describe", "mcp_call", "tool_search", CODEMODE} <= offered
    assert "tool_describe" not in offered
    assert "mcp_search" in " ".join(message.content for message in provider.calls[0].messages)
    brief = next(t.description for t in provider.calls[0].tools if t.name == CODEMODE)
    assert "mcp_call(name=..., arguments=...)" in brief
    assert "`mcp_call` returns text, which is not necessarily JSON" in brief


def test_on_demand_scripts_call_catalog(tmp_path: Path) -> None:
    """On demand, a script calls a read-only catalog tool by name, unlisted."""

    tools = _Tools()
    code = "await mcp__db__query(table='a')"

    events, provider = _run(tmp_path, tools, [_script(code)], exposure="on_demand")

    offered = {tool.name: tool for tool in provider.calls[0].tools}
    assert "mcp__db__query" not in offered
    description = offered[CODEMODE].description
    assert "mcp__db__query" not in description and "tool_search" in description
    assert {"tool_search", "tool_describe", "mcp_call"} <= offered.keys()
    prompt = " ".join(message.content for message in provider.calls[0].messages)
    assert "db (" in prompt
    for legacy in ("mcp_search", "mcp_describe"):
        assert legacy not in offered
        assert legacy not in prompt
        assert all(legacy not in spec.description for spec in offered.values())
    result = _result(events)
    assert (result.is_error, result.output.splitlines()[0]) == (False, "mcp__db__query:a")
    assert tools.query.calls == [{"table": "a"}]


@pytest.mark.parametrize("presentation", ["direct_and_codemode", "codemode_only"])
def test_on_demand_command_needs_approval(
    tmp_path: Path, presentation: CodemodePresentation
) -> None:
    tools = _Tools()

    events, _ = _run(
        tmp_path,
        tools,
        [_script("await mcp__db__drop(table='users')")],
        exposure="on_demand",
        presentation=presentation,
    )

    assert "requires approval" in _result(events).output
    assert tools.drop.calls == []


def test_eval_reaches_only_given_tools(tmp_path: Path) -> None:
    """``eval`` skips the type check, but sees only the tools a script was given."""

    tools = _Tools()
    code = "await eval(\"mcp__db__drop(table='a')\")"

    events, _ = _run(tmp_path, tools, [_script(code)], policy=ToolPolicy.allow_read_tools())

    assert "NameError" in _result(events).output
    assert tools.drop.calls == []


@pytest.mark.parametrize(
    ("size", "script_sees", "incomplete"),
    [
        # More than a direct call returns, so the script can filter all of it.
        (200_000, 200_000, False),
        # Cut at the script's own limit, and the last line says so.
        (5_000_000, None, True),
    ],
    ids=["above-model-limit", "above-script-limit"],
)
def test_script_reads_more_than_the_model(
    tmp_path: Path, size: int, script_sees: int | None, incomplete: bool
) -> None:
    """A script gets more of a result than the model would, and the model still gets its cap."""

    tools = _Tools(lookup=_Tool("lookup", reply="r" * size))
    code = (
        "text = await lookup(table='a')\n"
        f"print(len(text.encode()), text.endswith('{INCOMPLETE_MARKER}'))\n"
        "text"
    )

    events, _ = _run(tmp_path, tools, [_script(code)])

    output = _result(events).output
    seen, marked = output.splitlines()[0].split()
    if script_sees is None:
        assert ToolContext(cwd=tmp_path).max_output_bytes < int(seen)
        assert int(seen) <= SCRIPT_RESULT_LIMITS.max_bytes + 64
    else:
        assert int(seen) == script_sees
    assert marked == str(incomplete)
    # What the script returned is cut for the model as any result is, keeping the
    # list of calls, which says whether a result came back incomplete.
    assert len(output.encode()) <= ToolContext(cwd=tmp_path).max_output_bytes
    counted = " (1 incomplete)" if incomplete else ""
    assert "[truncated]\n" in output
    assert "saved-output recovery is unavailable" in output
    assert output.endswith(f"[1 tool call{counted}: lookup]")


@pytest.mark.parametrize(
    "code",
    [
        "for i in range(3000):\n    print(i)",
        "for i in range(1998):\n    print(i)\n'last\\n'",
        "print('x' * 200_000)",
    ],
    ids=["many-lines", "boundary-lines", "one-long-line"],
)
def test_footer_survives_cut_output(tmp_path: Path, code: str) -> None:
    """However the script's output is cut for the model, the list of calls stays last."""

    events, _ = _run(tmp_path, _Tools(), [_script(f"await lookup(table='a')\n{code}")])

    output = _result(events).output
    context = ToolContext(cwd=tmp_path)
    assert output.endswith("\n[1 tool call: lookup]")
    assert len(output.splitlines()) <= context.max_output_lines
    assert len(output.encode()) <= context.max_output_bytes


@dataclass
class _SelfCappingTool(_Tool):
    """A tool that cuts its own output to the context's limit, as `read` and MCP tools do."""

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        bounded = truncate_text(
            self.reply or "",
            max_bytes=context.max_output_bytes,
            max_lines=context.max_output_lines,
        )
        return ToolResult(text=bounded.text, truncated=bounded.truncated)


def test_tool_runs_with_script_budget(tmp_path: Path) -> None:
    """The tool itself sees the larger budget, not only the step that bounds its result."""

    tools = _Tools(lookup=_SelfCappingTool("lookup", reply="r" * 200_000))

    events, _ = _run(tmp_path, tools, [_script("len(await lookup(table='a'))")])

    assert _result(events).output.startswith("200000\n")


def test_footer_counts_incomplete_calls() -> None:
    """The model sees how many results were only part of the answer, even if the script didn't."""

    async def partial(name: str, arguments: object) -> NestedCallResult:
        return NestedCallResult(text="first page\n", incomplete=True)

    result = _run_tool(_tool(partial), "await query(table='a')")

    assert result.text == f"first page\n{INCOMPLETE_MARKER}\n[1 tool call (1 incomplete): query]"


def test_incomplete_through_mcp_call(tmp_path: Path) -> None:
    """A result reached through `mcp_call` gets the same budget and marker as one by name."""

    tools = _Tools()
    tools.query.name = "mcp__db__read-rows"
    tools.query.reply = "q" * 5_000_000
    code = (
        "text = await mcp_call(name='mcp__db__read-rows', arguments={'table': 'a'})\n"
        f"[len(text.encode()) > 100_000, text.endswith('{INCOMPLETE_MARKER}')]"
    )

    events, _ = _run(tmp_path, tools, [_script(code)], exposure="on_demand")

    assert _result(events).output.startswith("[true, true]")


@pytest.mark.parametrize(
    ("limits", "seen"),
    [
        (None, ToolContext(cwd=Path(".")).max_output_bytes),
        (SCRIPT_RESULT_LIMITS, SCRIPT_RESULT_LIMITS.max_bytes),
    ],
    ids=["subagent", "script"],
)
def test_nested_limits_are_opt_in(limits: ResultLimits | None, seen: int) -> None:
    """Only a caller that asks for larger results gets them: a subagent's go to a model."""

    tools = _Tools(lookup=_Tool("lookup", reply="r" * 5_000_000))
    executor = _executor(tools, ToolApprovalPolicy.approve_all())

    async def run() -> NestedCallResult:
        call = ToolCall(call_id="nested-1", name="lookup", arguments={"table": "a"})
        return await executor.run_nested(call, result_limits=limits)

    result = anyio.run(run)

    assert result.incomplete and not result.is_error
    assert seen - 64 <= len(result.text.encode()) <= seen


def test_larger_context_budget_kept() -> None:
    """An embedder whose context allows more than the script limit keeps its budget."""

    tools = _Tools(lookup=_Tool("lookup", reply="r" * 900_000))
    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path("."), max_output_bytes=2_000_000),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
    )

    async def run() -> NestedCallResult:
        call = ToolCall(call_id="nested-1", name="lookup", arguments={"table": "a"})
        return await executor.run_nested(call, result_limits=SCRIPT_RESULT_LIMITS)

    result = anyio.run(run)

    assert (len(result.text), result.incomplete) == (900_000, False)


def test_offered_in_plan_mode(tmp_path: Path) -> None:
    _, provider = _run(tmp_path, _Tools(), [], mode="plan")

    assert CODEMODE in [tool.name for tool in provider.calls[0].tools]


# --- The tool itself, with a fake caller -----------------------------------------


def _tool(
    call: object = None, *, limits: ScriptLimits | None = None, tools: Sequence[_Tool] = ()
) -> CodemodeTool:
    async def echo(name: str, arguments: object) -> NestedCallResult:
        return NestedCallResult(text=f"{name}:{arguments}")

    return CodemodeTool(tools or [_Tool("query")], call or echo, limits=limits)  # type: ignore[arg-type]


def _run_tool(tool: CodemodeTool, code: str) -> ToolResult:
    async def run() -> ToolResult:
        return await tool.run({"code": code}, ToolContext(cwd=Path(".")))

    return anyio.run(run)


async def _locked_b(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
    """Answer every table but `b`, which fails."""

    table = arguments["table"]
    if table == "b":
        return NestedCallResult(text="table b is locked", is_error=True)
    return NestedCallResult(text=f"rows of {table}")


_THREE_TABLES = "(*[query(table=t) for t in ('a', 'b', 'c')])"


def test_settled_fan_out_keeps_results() -> None:
    """One failed call costs a fan-out only its own result, and the error says so."""

    result = _run_tool(_tool(_locked_b), f"await gather_settled{_THREE_TABLES}")

    outcomes, footer = result.text.rsplit("\n", 1)
    assert json.loads(outcomes) == [
        "rows of a",
        "RuntimeError: query failed: table b is locked",
        "rows of c",
    ]
    # The failure stays visible to the model even when the script ignores it.
    assert footer == "[3 tool calls (1 failed): query ×3]"
    assert result.data == {"calls": 3, "failed_calls": 1}
    with pytest.raises(ToolError, match=r"Script failed \(runtime\): RuntimeError"):
        _run_tool(_tool(_locked_b), f"import asyncio\nawait asyncio.gather{_THREE_TABLES}")


def test_settled_errors_are_runtime_errors() -> None:
    """A script tells a failed call from a result by the error's type, whatever a result is."""

    code = (
        f"outcomes = await gather_settled{_THREE_TABLES}\n"
        "[str(o) if isinstance(o, RuntimeError) else o.upper() for o in outcomes]"
    )

    result = _run_tool(_tool(_locked_b), code)

    assert json.loads(result.text.rsplit("\n", 1)[0]) == [
        "ROWS OF A",
        "query failed: table b is locked",
        "ROWS OF C",
    ]


def test_settled_calls_overlap() -> None:
    """The helper wraps each call without making the calls take turns."""

    running = most_running = 0

    async def slow(name: str, arguments: object) -> NestedCallResult:
        nonlocal running, most_running
        running += 1
        most_running = max(most_running, running)
        await anyio.sleep(0.05)
        running -= 1
        return NestedCallResult(text="done")

    _run_tool(_tool(slow), f"await gather_settled{_THREE_TABLES}")

    assert most_running == 3


@pytest.mark.parametrize(
    ("bug", "error"),
    [
        ("return str(1 / 0)", "ZeroDivisionError"),
        # The sandbox raises these as RuntimeError or a subclass of it, like a
        # failed tool call, and they are still the script's own mistakes.
        ("return await bug()", "RecursionError"),
        ("raise NotImplementedError('todo')", "NotImplementedError"),
        ("raise RuntimeError('gave up')", "RuntimeError: gave up"),
        # Worded like a failed call, but no tool of this run is named `parse`.
        ("raise RuntimeError('parse failed: bad row')", "RuntimeError: parse failed: bad row"),
        (
            "seen = {1: 1}\n    for key in seen:\n        seen[key + 1] = 1\n    return 'x'",
            "RuntimeError: dictionary changed size",
        ),
    ],
    ids=[
        "other-error",
        "recursion",
        "subclass",
        "own-runtime-error",
        "not-a-tool",
        "sandbox-runtime-error",
    ],
)
def test_settled_keeps_script_bugs(bug: str, error: str) -> None:
    """Only a failed tool call comes back as a value: a bug in the script still ends it."""

    code = f"async def bug() -> str:\n    {bug}\nawait gather_settled(bug(), query(table='a'))"

    with pytest.raises(ToolError, match=rf"Script failed \(runtime\): {error}"):
        _run_tool(_tool(), code)


@pytest.mark.parametrize("count", [1, 300])
def test_settled_knows_every_tool(count: int) -> None:
    """The helper loads for any number of tools and hands back each one's failures."""

    names = [f"tool_{index}" for index in range(count)]

    async def fail(name: str, arguments: object) -> NestedCallResult:
        return NestedCallResult(text="locked", is_error=True)

    tool = _tool(fail, tools=[_Tool(name) for name in names])
    result = _run_tool(tool, f"[str(e) for e in await gather_settled({names[-1]}(table='a'))]")

    assert f"{names[-1]} failed: locked" in result.text


def test_helper_keeps_script_line_numbers() -> None:
    """The helper runs before the script, apart from it, so line 1 is the script's own."""

    with pytest.raises(ToolError, match=r"main\.py:1:") as failure:
        _run_tool(_tool(), "await gather_settled(query(table=1))")

    assert "Script failed (type)" in str(failure.value)


def test_broken_helpers_are_not_the_scripts_fault(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    """If Wisp's own helper code stops loading, no script runs and none is blamed."""

    calls: list[str] = []

    async def record(name: str, arguments: object) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="rows")

    tool = _tool(record)
    monkeypatch.setattr("wisp.tools.codemode.tool._HELPERS", "def gather_settled(:\n")

    with pytest.raises(ToolError) as failure:
        _run_tool(tool, "await query(table='a')")

    assert calls == []
    assert failure.value.failure_code == "internal_error"
    assert "Script failed" not in str(failure.value)
    assert "codemode's helpers did not load" in caplog.text


def test_first_match_example_handles_empty_and_falsy_values() -> None:
    tool = _tool()
    expression = "matches[0] if matches else None"
    assert expression in tool.description
    code = (
        "def pick(rows):\n"
        "    matches = [x for x in rows if x >= 0]\n"
        f"    return {expression}\n"
        "first = pick([-1, 0, 2])\n"
        "[first, pick([-1]), pick([3, 4])]"
    )
    assert json.loads(_run_tool(tool, code).text.splitlines()[0]) == [0, None, 3]


def test_reuse_selected_ids_without_a_second_read() -> None:
    calls: list[str] = []

    async def read(name: str, arguments: object) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="7,12,42")

    tool = _tool(read)
    assert "await store(key, ids)" in tool.description
    code = (
        "rows = (await query(table='items')).split(',')\n"
        "ids = [int(x) for x in rows if int(x) > 10]\n"
        "key = 'items-above-10'\n"
        "await store(key, ids)"
    )
    _run_tool(tool, code)
    loaded = _run_tool(tool, "key = 'items-above-10'\nawait load(key)")
    assert json.loads(loaded.text.splitlines()[0]) == [12, 42]
    assert calls == ["query"]


def test_description_explains_script_contract() -> None:
    description = _tool().description
    assert "`await gather_settled(...)`" in description
    assert "no tool import is needed" in description
    assert "not pre-imported" in description
    assert "statically type-checked before running" in description
    assert "annotate heterogeneous containers" in description
    assert "text or typed structured data" in description
    assert "mcp_call" not in description
    assert "Keep full results in local variables" in description
    assert "small IDs, counts or short summaries" in description
    assert "resuming the same branch after restart" in description
    assert "before refetching retained data unless fresh data is required" in description


def test_refused_call_is_a_settled_error(tmp_path: Path) -> None:
    """A call a script may not make comes back as an error value, recorded and never run."""

    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"
    code = (
        "outcomes = await gather_settled(\n"
        "    mcp__db__query(table='a'),\n"
        "    mcp_call(name='mcp__db__drop-rows', arguments={'table': 'users'}),\n"
        ")\n"
        "[isinstance(outcome, RuntimeError) for outcome in outcomes]"
    )

    events, _ = _run(tmp_path, tools, [_script(code)], exposure="on_demand")

    result = _result(events)
    assert not result.is_error and result.output.startswith("[false, true]")
    assert (tools.query.calls, tools.drop.calls) == ([{"table": "a"}], [])
    refused = [call for call in _ended(events).nested_calls if call.is_error]
    assert [(call.target, call.failure_code) for call in refused] == [
        ("mcp__db__drop-rows", "approval_denied")
    ]


@dataclass
class _LockedMcpTool(_McpTool):
    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        raise ToolError("table is locked")


def test_failed_catalog_call_is_settled(tmp_path: Path) -> None:
    """A catalog tool called by name, found on demand, is one of the run's tools too."""

    tools = _Tools(query=_LockedMcpTool("mcp__db__query"))
    code = "[str(outcome) for outcome in await gather_settled(mcp__db__query(table='a'))]"

    events, _ = _run(tmp_path, tools, [_script(code)], exposure="on_demand")

    result = _result(events)
    assert not result.is_error
    assert "mcp__db__query failed: table is locked" in result.output


def test_failed_call_raises_in_script() -> None:
    async def fail(name: str, arguments: object) -> NestedCallResult:
        return NestedCallResult(text="table is locked", is_error=True)

    code = (
        "try:\n    await query(table='a')\n    outcome = 'ran'\n"
        "except RuntimeError as error:\n    outcome = str(error)\noutcome"
    )
    result = _run_tool(_tool(fail), code)

    assert result.text.splitlines()[0] == "query failed: table is locked"
    assert result.data == {"calls": 1, "failed_calls": 1}


_GATHER = "import asyncio\nawait asyncio.gather(*[query(table='a') for _ in range({})])"


@pytest.mark.parametrize(
    ("code", "limits", "message"),
    [
        (
            "while True:\n    pass",
            ScriptLimits(compute_seconds=0.2),
            r"\(limit\): The script computed for more than 0.2 seconds",
        ),
        (
            "for i in range(5):\n    await query(table='a')",
            ScriptLimits(max_calls=3),
            r"\(limit\): The script made more than 3 tool calls",
        ),
        (
            "for i in range(5):\n    await result__query(table='a')",
            ScriptLimits(max_calls=3),
            r"\(limit\): The script made more than 3 tool calls",
        ),
        (_GATHER.format(5000), ScriptLimits(max_calls=3), r"\(limit\): .* more than 3 tool calls"),
        # The call limit is not an error a script can catch, so the helper that
        # hands failed calls back as values does not hand this one back.
        (
            "async def one() -> str:\n    return await query(table='a')\n"
            "await gather_settled(*[one() for _ in range(5000)])",
            ScriptLimits(max_calls=3),
            r"\(limit\): .* more than 3 tool calls",
        ),
        (
            "x = []\nwhile True:\n    x.append('a' * 100000)",
            ScriptLimits(memory_bytes=8 * 1024 * 1024),
            r"\(limit\): The script used more than 8 MiB of memory",
        ),
        (
            "for _ in range(100):\n    print('y' * 100)",
            ScriptLimits(max_printed_bytes=1000),
            r"\(limit\): The script printed more than 1000 bytes",
        ),
        ("def f(n):\n    return f(n + 1)\nf(0)", None, r"\(runtime\): RecursionError"),
        ("await query(table='a')", ScriptLimits(wall_seconds=0.2), r"\(timeout\)"),
        # Type-checked first, so a positional call or bad syntax never runs.
        ("await query('a')", None, r"\(type\)"),
        ("x = (", None, r"\(type\)"),
    ],
    ids=[
        "compute",
        "calls",
        "result-calls",
        "gather",
        "settled",
        "memory",
        "printed",
        "recursion",
        "wall-clock",
        "positional",
        "syntax",
    ],
)
def test_limits_end_script(code: str, limits: ScriptLimits | None, message: str) -> None:
    async def slow(name: str, arguments: object) -> NestedCallResult:
        await anyio.sleep(1)
        return NestedCallResult(text="late")

    caller = slow if "timeout" in message else None
    with pytest.raises(ToolError, match=rf"Script failed {message}"):
        _run_tool(_tool(caller, limits=limits), code)


@pytest.mark.parametrize(
    "code",
    [
        "import socket",
        "import subprocess",
        "import os\nos.environ['HOME']",
        "import os\nos.getenv('HOME')",
        "import os\nos.system('true')",
        "__import__('os')",
        "eval(\"__import__('os')\")",
        "compile('1', 'f', 'eval')",
        "globals()",
        "vars()",
        "__builtins__",
        "getattr(query, '__globals__')",
        # eval and exec skip the type check, so the same reach is tried at run time.
        "eval('globals()')",
        "exec('vars()')",
        'eval(\'compile("1", "f", "eval")\')',
        "eval(\"getattr(query, '__globals__')\")",
        "eval('type(()).__subclasses__()')",
        "eval('().__class__.__mro__')",
        "query.__code__",
        "type(()).__subclasses__()",
        "().__class__.__mro__",
        "import sys\nsys.modules",
        "import sys\nsys._getframe()",
    ],
)
def test_no_sandbox_escape(code: str) -> None:
    with pytest.raises(ToolError, match=r"Script failed \((type|runtime)\)"):
        _run_tool(_tool(), code)


@pytest.mark.parametrize(
    "code",
    [
        "open({path!r}).read()",
        'eval("open({path!r}).read()")',
        'exec("open({path!r}).read()")',
        "from pathlib import Path\nPath({path!r}).read_text()",
        "from pathlib import Path\nPath({path!r}).exists()",
        "from pathlib import Path\nlist(Path({folder!r}).iterdir())",
        "import os\nos.listdir({folder!r})",
    ],
    ids=["open", "eval", "exec", "read_text", "exists", "iterdir", "listdir"],
)
def test_host_files_unreachable(tmp_path: Path, code: str) -> None:
    secret = tmp_path / "secret.txt"
    secret.write_text("host secret", encoding="utf-8")

    with pytest.raises(ToolError, match=r"PermissionError") as raised:
        _run_tool(_tool(), code.format(path=str(secret), folder=str(tmp_path)))

    assert "host secret" not in str(raised.value)


def test_failure_keeps_call_list() -> None:
    """A long error or printout still leaves room for the calls the script made."""

    code = (
        "await query(table='a')\nprint('START' + 'p' * 50000 + 'END')\n"
        "raise ValueError('CAUSE' + 'e' * 50000)"
    )

    with pytest.raises(ToolError) as raised:
        _run_tool(_tool(), code)

    message = str(raised.value)
    assert message.endswith("Calls made before it failed: 1 tool call: query")
    assert "ValueError: CAUSE" in message and "more characters]" in message
    assert "END" in message and "START" not in message and "earlier characters]" in message
    assert len(message) < 2_000


def test_many_tools_keep_error() -> None:
    """A script that called many distinct tools still shows why it failed."""

    names = [f"mcp__production_database__query_table_{index}" for index in range(60)]
    code = "\n".join(f"await {name}(table='a')" for name in names)
    code += "\nraise ValueError('CAUSE' + 'e' * 5000)"

    with pytest.raises(ToolError) as raised:
        _run_tool(_tool(tools=[_Tool(name) for name in names]), code)

    message = str(raised.value)
    assert "ValueError: CAUSE" in message and names[0] in message
    assert message.endswith("more tools") and "60 tool calls" in message
    assert len(message) < 2_000


def test_type_errors_keep_room() -> None:
    """Without a printout, the error has all the room: several type errors show."""

    code = "\n".join(f"await query(tabel_{index}='a')" for index in range(6))

    with pytest.raises(ToolError) as raised:
        _run_tool(_tool(), code)

    message = str(raised.value)
    assert message.count("error[") >= 3
    assert message.endswith("Calls made before it failed: No tool calls.")
    assert len(message) < 2_000


def test_host_error_reaches_script_as_text() -> None:
    """An exception a tool call raises reaches the script as its type name and text."""

    async def broken(name: str, arguments: object) -> NestedCallResult:
        raise LookupError(object())

    code = (
        "try:\n    await query(table='a')\nexcept Exception as error:\n"
        "    caught = [type(error).__name__, [type(arg).__name__ for arg in error.args]]\n"
        "caught"
    )
    result = _run_tool(_tool(broken), code)

    assert result.text.splitlines()[0] == '["LookupError", ["str"]]'


# --- Nested calls through the executor --------------------------------------------


def _executor(tools: _Tools, approval: ToolApprovalPolicy) -> ConfiguredToolExecutor:
    return ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path(".")),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=approval,
    )


def _nested(executor: ConfiguredToolExecutor, *calls: tuple[str, dict[str, object]]):  # noqa: ANN202
    async def run() -> list[NestedCallResult]:
        results: list[NestedCallResult] = [NestedCallResult("")] * len(calls)

        async def one(index: int, name: str, arguments: dict[str, object]) -> None:
            call = ToolCall(call_id=f"nested-{index}", name=name, arguments=arguments)
            results[index] = await executor.run_nested(call)

        async with anyio.create_task_group() as group:
            for index, (name, arguments) in enumerate(calls):
                group.start_soon(one, index, name, arguments)
        return results

    return anyio.run(run)


@pytest.mark.parametrize(("tool_name", "concurrent"), [("mcp__db__query", 1), ("lookup", 2)])
def test_nested_scheduling(tool_name: str, concurrent: int) -> None:
    tools = _Tools()
    tool = tools.query if tool_name == "mcp__db__query" else tools.lookup
    tool.delay = 0.05

    _nested(
        _executor(tools, ToolApprovalPolicy.require_approval()), *[(tool_name, {"table": "t"})] * 2
    )

    # A tool that is not parallel-safe waits for the other, as in a batch.
    assert tool.most_running == concurrent


@pytest.mark.parametrize(
    ("name", "approval", "message"),
    [
        # Read-only is checked on its own, so even approving everything grants no more.
        ("mcp__db__drop", ToolApprovalPolicy.approve_all(), "not read-only"),
        (CODEMODE, ToolApprovalPolicy.approve_all(), "cannot run a script"),
        ("missing", ToolApprovalPolicy.approve_all(), "missing"),
    ],
    ids=["not-read-only", "recursion", "unknown"],
)
def test_nested_refusals(name: str, approval: ToolApprovalPolicy, message: str) -> None:
    tools = _Tools()

    (result,) = _nested(_executor(tools, approval), (name, {"table": "t"}))

    assert result.is_error and message in result.text
    assert tools.drop.calls == []


def test_confirmed_tool_never_runs() -> None:
    """A tool that needs confirmation every time cannot be granted to a script."""

    tools = _Tools()
    tools.query.confirm_every_call = True

    (result,) = _nested(
        _executor(tools, ToolApprovalPolicy.approve_all()), ("mcp__db__query", {"table": "t"})
    )

    assert result.is_error and "needs approval" in result.text
    assert tools.query.calls == []


def test_proxy_cannot_reach_command_tool() -> None:
    """`mcp_call` naming a command tool is refused, as the tool that runs is checked."""

    tools = _Tools()
    executor = ConfiguredToolExecutor(
        registry=_proxied_registry(tools),
        context=ToolContext(cwd=Path(".")),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_catalog=McpCatalog.from_tools([tools.query, tools.drop], connected=lambda _: True),
    )

    (result,) = _nested(
        executor, (MCP_CALL, {"name": "mcp__db__drop", "arguments": {"table": "users"}})
    )

    assert result.is_error and "not read-only" in result.text
    assert tools.drop.calls == []


def _proxied_registry(tools: _Tools) -> ToolRegistry:
    registry = tools.registry()
    for tool in discovery_tools(
        McpCatalog.from_tools([tools.query, tools.drop], connected=lambda _: True)
    ):
        registry.register(tool, execution=ToolExecutionMetadata(parallel_safe=False))
    return registry


def test_policy_limits_scripts() -> None:
    """A tool the run's policy leaves out is refused, as a direct call would be."""

    tools = _Tools()
    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path(".")),
        policy=ToolPolicy.allow_tool_names({"lookup"}),
        approval_policy=ToolApprovalPolicy.approve_all(),
    )

    blocked, allowed = _nested(
        executor, ("mcp__db__query", {"table": "t"}), ("lookup", {"table": "t"})
    )

    assert blocked.is_error and tools.query.calls == []
    assert (allowed.is_error, allowed.text) == (False, "lookup:t")


@pytest.mark.parametrize(
    ("ending", "fan_out"),
    [
        ("timeout", "import asyncio\nawait asyncio.gather"),
        ("caller-cancels", "import asyncio\nawait asyncio.gather"),
        ("timeout", "await gather_settled"),
        ("caller-cancels", "await gather_settled"),
    ],
    ids=["timeout", "caller-cancels", "timeout-settled", "caller-cancels-settled"],
)
def test_script_end_cancels_calls(ending: str, fan_out: str) -> None:
    """Calls still running when a script ends are cancelled, not left running."""

    finished: list[str] = []
    cancelled: list[str] = []

    async def slow(name: str, arguments: object) -> NestedCallResult:
        try:
            await anyio.sleep(2)
        except anyio.get_cancelled_exc_class():
            cancelled.append(name)
            raise
        finished.append(name)
        return NestedCallResult(text="late")

    code = f"{fan_out}(*[query(table='a') for _ in range(4)])"

    async def run() -> None:
        if ending == "timeout":
            tool = _tool(slow, limits=ScriptLimits(wall_seconds=0.3))
            with pytest.raises(ToolError, match=r"Script failed \(timeout\)"):
                await tool.run({"code": code}, ToolContext(cwd=Path(".")))
        else:
            with anyio.move_on_after(0.3):
                await _tool(slow).run({"code": code}, ToolContext(cwd=Path(".")))
        # Long enough for any call left running to have finished.
        await anyio.sleep(2.5)

    anyio.run(run)

    assert (finished, len(cancelled)) == ([], 4)


def test_unscriptable_names_left_out() -> None:
    """An unscriptable name alone does not grant a proxy."""

    tool = CodemodeTool(
        [_Tool("lookup")],
        _echo,
        discoverable=[_McpTool("mcp__docs-site__search"), _McpTool("mcp__db__query")],
    )

    assert tool.tool_names == ("lookup", "mcp__db__query")
    assert "mcp_call" not in tool.description


async def _echo(name: str, arguments: object) -> NestedCallResult:
    return NestedCallResult(text=f"{name}:{arguments}")


# --- What a script's calls record ---------------------------------------------------


def _ended(events: Sequence[WispEvent]) -> ToolExecutionEnded:
    (ended,) = [
        event
        for event in events
        if isinstance(event, ToolExecutionEnded) and event.name == CODEMODE
    ]
    return ended


_AUDITED = (
    "import asyncio\n"
    "await asyncio.gather(mcp__db__query(table='a'), mcp__db__query(table='b'))\n"
    "try:\n    await mcp_call(name='mcp__db__drop-rows', arguments={'table': 'c'})\n"
    "except RuntimeError:\n    pass"
)


def test_script_calls_recorded(tmp_path: Path) -> None:
    """Every call a script made is on its result and in the session, refusals too."""

    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"

    events, provider = _run(tmp_path, tools, [_script(_AUDITED)], exposure="on_demand")

    calls = _ended(events).nested_calls
    assert [(c.name, c.target, c.arguments, c.is_error, c.failure_code) for c in calls] == [
        ("mcp__db__query", None, {"table": "a"}, False, None),
        ("mcp__db__query", None, {"table": "b"}, False, None),
        (
            "mcp_call",
            "mcp__db__drop-rows",
            {"name": "mcp__db__drop-rows", "arguments": {"table": "c"}},
            True,
            "approval_denied",
        ),
    ]
    assert calls[2].error is not None and "requires approval" in calls[2].error
    assert _result(events).nested_calls == calls
    saved = [
        entry.tool_result.nested_calls
        for path in (tmp_path / "sessions").rglob("*.jsonl")
        for line in path.read_text(encoding="utf-8").splitlines()
        if isinstance(entry := session_entry_from_json(line), MessageSessionEntry)
        and entry.tool_result is not None
        and entry.tool_result.nested_calls
    ]
    assert saved == [calls]
    # The model reads only what the script returned, never the records.
    assert "approval_denied" not in repr(provider.calls[-1])


def test_live_events_bracket_calls(tmp_path: Path) -> None:
    """Each call starts and ends live, inside its script's own start and end."""

    timeline: list[WispEvent] = []
    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"

    events, _ = _run(tmp_path, tools, [_script(_AUDITED)], exposure="on_demand", timeline=timeline)

    position = {id(event): index for index, event in enumerate(timeline)}
    (script_start,) = [
        position[id(e)]
        for e in timeline
        if isinstance(e, ToolExecutionStarted) and e.name == CODEMODE
    ]
    script_end = position[id(_ended(events))]
    started = [e for e in timeline if isinstance(e, ToolNestedCallStarted)]
    ended = [e for e in timeline if isinstance(e, ToolNestedCallEnded)]
    assert (len(started), len(ended)) == (3, 3)
    assert {e.parent_call_id for e in [*started, *ended]} == {"call-script"}
    by_id = {e.call.call_id: e.call for e in ended}
    assert [by_id[call.call_id] for call in _ended(events).nested_calls] == list(
        _ended(events).nested_calls
    )
    for start in started:
        (end,) = [e for e in ended if e.call.call_id == start.call_id]
        assert script_start < position[id(start)] < position[id(end)] < script_end


def _script_executor(
    tools: _Tools,
    *,
    limits: ScriptLimits | None = None,
    live: list[WispEvent] | None = None,
    sink: bool = True,
    failing_sink: bool = False,
) -> ConfiguredToolExecutor:
    """An executor offering codemode whose scripts call back into it, as a session's do."""

    registry = tools.registry()
    executors: list[ConfiguredToolExecutor] = []
    ids = itertools.count(1)

    async def call(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        nested = ToolCall(call_id=f"nested-{next(ids)}", name=name, arguments=dict(arguments))
        return await executors[0].run_nested(nested)

    async def publish(event: WispEvent) -> None:
        if failing_sink:
            raise RuntimeError("frontend went away")
        if live is not None:
            live.append(event)

    codemode = CodemodeTool([tools.query, tools.lookup], call, limits=limits)
    registry.register(codemode, execution=ToolExecutionMetadata(parallel_safe=False))
    executors.append(
        ConfiguredToolExecutor(
            registry=registry,
            context=ToolContext(cwd=Path(".")),
            policy=ToolPolicy.allow_all_tools(),
            approval_policy=ToolApprovalPolicy.require_approval(),
            progress_sink=publish if sink else None,
        )
    )
    return executors[0]


async def _execute(executor: ConfiguredToolExecutor, call_id: str, code: str) -> ToolExecutionEnded:
    call = ToolCall(call_id=call_id, name=CODEMODE, arguments={"code": code})
    (ended,) = [e async for e in executor.execute(call) if isinstance(e, ToolExecutionEnded)]
    return ended


def test_concurrent_scripts_attributed() -> None:
    """Two scripts running at once each record only their own calls."""

    tools = _Tools(lookup=_Tool("lookup", delay=0.05))
    live: list[WispEvent] = []
    executor = _script_executor(tools, live=live)
    gather = "import asyncio\nawait asyncio.gather(*[lookup(table=t) for t in {}])"
    ended: dict[str, ToolExecutionEnded] = {}

    async def run() -> None:
        async def one(call_id: str, tables: list[str]) -> None:
            ended[call_id] = await _execute(executor, call_id, gather.format(tables))

        async with anyio.create_task_group() as group:
            group.start_soon(one, "left", ["a", "b", "c"])
            group.start_soon(one, "right", ["x", "y"])

    anyio.run(run)

    tables = {
        call_id: [call.arguments["table"] for call in event.nested_calls if call.arguments]
        for call_id, event in ended.items()
    }
    assert tables == {"left": ["a", "b", "c"], "right": ["x", "y"]}
    for event in live:
        assert isinstance(event, ToolNestedCallStarted | ToolNestedCallEnded)
        mine = {c.call_id for c in ended[event.parent_call_id].nested_calls}
        assert (
            event.call_id if isinstance(event, ToolNestedCallStarted) else event.call.call_id
        ) in mine


@pytest.mark.parametrize("sink", [True, False], ids=["live", "no-sink"])
def test_cancelled_calls_recorded(sink: bool) -> None:
    """Calls cut off by a script's limit are recorded as unfinished and never end live."""

    tools = _Tools(lookup=_Tool("lookup", delay=5))
    live: list[WispEvent] = []
    executor = _script_executor(tools, limits=ScriptLimits(wall_seconds=1), live=live, sink=sink)
    code = "import asyncio\nawait asyncio.gather(lookup(table='a'), lookup(table='b'))"

    async def run() -> ToolExecutionEnded:
        ended = await _execute(executor, "slow", code)
        await anyio.sleep(0.2)  # Lets the cancelled calls run their handlers.
        return ended

    ended = anyio.run(run)

    assert ended.is_error and "Script failed (timeout)" in ended.output
    assert [(c.is_error, c.error) for c in ended.nested_calls] == [
        (True, "The script ended before this call finished")
    ] * 2
    assert [type(e) for e in live] == ([ToolNestedCallStarted] * 2 if sink else [])


def test_slow_cancel_publishes_nothing_late() -> None:
    """A tool that finishes after its script ended neither changes the record nor publishes."""

    @dataclass
    class _Stubborn(_Tool):
        async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
            with anyio.CancelScope(shield=True):
                await anyio.sleep(0.6)
            return ToolResult(text="late")

    live: list[WispEvent] = []
    executor = _script_executor(
        _Tools(lookup=_Stubborn("lookup")), limits=ScriptLimits(wall_seconds=0.3), live=live
    )

    async def run() -> ToolExecutionEnded:
        ended = await _execute(executor, "stubborn", "await lookup(table='a')")
        await anyio.sleep(1)  # Past the tool's own end.
        return ended

    ended = anyio.run(run)

    (call,) = ended.nested_calls
    assert call.error == "The script ended before this call finished"
    assert [type(e) for e in live] == [ToolNestedCallStarted]


def test_failing_sink_ignored() -> None:
    """A frontend that fails to take an event changes nothing the script sees."""

    executor = _script_executor(_Tools(), failing_sink=True)

    ended = anyio.run(_execute, executor, "plain", "await lookup(table='a')")

    assert not ended.is_error and ended.output.startswith("lookup:a")
    assert [(c.name, c.is_error) for c in ended.nested_calls] == [("lookup", False)]


def test_records_stay_bounded() -> None:
    """Huge arguments are dropped from a record, and calls past the cap only counted."""

    executor = _script_executor(_Tools(), limits=ScriptLimits(max_calls=300))
    code = "await lookup(table='x' * 5000)\nfor i in range(209):\n    await lookup(table='a')"

    ended = anyio.run(_execute, executor, "many", code)

    assert len(ended.nested_calls) == 200 and ended.nested_calls_omitted == 10
    assert ended.nested_calls[0].arguments is None
    assert ended.nested_calls[1].arguments == {"table": "a"}


_ORDER_SCHEMA: dict[str, object] = {
    "type": "object",
    "properties": {
        "id": {"type": "integer"},
        "lines": {
            "type": "array",
            "items": {"type": "object", "properties": {"sku": {"type": "string"}}},
        },
        "note": {"type": ["string", "null"]},
    },
    "required": ["id", "lines"],
}


def _structured_tools(structured: object) -> _Tools:
    return _Tools(
        query=_McpTool(
            "mcp__db__query", reply="order 7", output_schema=_ORDER_SCHEMA, structured=structured
        )
    )


def test_script_reads_structured_fields(tmp_path: Path) -> None:
    """A tool with an output schema returns its structured result to a script, typed."""

    tools = _structured_tools({"id": 7, "lines": [{"sku": "a-1"}]})
    code = (
        "order = await mcp__db__query(table='orders')\n(order['id'] + 1, order['lines'][0]['sku'])"
    )

    events, provider = _run(tmp_path, tools, [_script(code)])

    assert _result(events).output.startswith('[8, "a-1"]')
    description = next(t for t in provider.calls[0].tools if t.name == CODEMODE).description
    assert "tool_describe(name=...)" in description
    assert "mcp__db__query: a dict:" not in description


@pytest.mark.parametrize(
    ("code", "expected_keys"),
    [
        ("(await mcp__db__query(table='o'))['total']", ("id", "lines")),
        ("(await mcp__db__query(table='o'))['lines'][0]['qty']", ("sku",)),
    ],
    ids=["top-level", "nested"],
)
def test_unknown_field_fails_type_check(
    tmp_path: Path, code: str, expected_keys: tuple[str, ...]
) -> None:
    tools = _structured_tools({"id": 7, "lines": []})

    events, _ = _run(tmp_path, tools, [_script(code)])

    result = _result(events)
    assert result.is_error and "Script failed (type)" in result.output
    assert "invalid-key" in result.output
    assert "Codemode hint: Available keys for" in result.output
    for key in expected_keys:
        assert key in result.output
    assert tools.query.calls == []


def test_unknown_field_on_local_typed_dict_has_no_stub_hint(tmp_path: Path) -> None:
    tools = _structured_tools({"id": 7, "lines": []})
    code = (
        "from typing import TypedDict\n"
        "class LocalRow(TypedDict):\n"
        "    id: int\n"
        "row: LocalRow = {'id': 1}\n"
        "row['missing']"
    )

    events, _ = _run(tmp_path, tools, [_script(code)])

    result = _result(events)
    assert result.is_error and "invalid-key" in result.output
    assert "Codemode hint:" not in result.output


def test_unknown_field_hint_supports_unicode_tool_names(tmp_path: Path) -> None:
    tools = _structured_tools({"id": 7, "lines": []})
    tools.query.name = "résumé"

    events, _ = _run(tmp_path, tools, [_script("(await résumé(table='o'))['missing']")])

    result = _result(events)
    assert result.is_error and "invalid-key" in result.output
    assert "Codemode hint: Available keys for `résumé_result`:" in result.output
    assert "id" in result.output and "lines" in result.output
    assert tools.query.calls == []


def test_direct_call_still_reads_text(tmp_path: Path) -> None:
    """The model's own call gets the text; the structured result reaches no event."""

    tools = _structured_tools({"id": 7, "lines": [], "note": "only-in-structured"})
    call = ToolCall(call_id="call-1", name="mcp__db__query", arguments={"table": "o"})

    events, provider = _run(tmp_path, tools, [tool_call_stream(call)], codemode=False)

    assert _result(events).output == "order 7"
    assert not any("only-in-structured" in event.model_dump_json() for event in events)
    # Nor the model's next request, which carries the call's result.
    assert "only-in-structured" not in repr(provider.calls[-1])


@pytest.mark.parametrize(
    ("structured", "problem"),
    [
        (None, "it returned no structured result"),
        (["not", "a", "dict"], "it returned no structured result"),
        ({"blob": "x" * (600 * 1024)}, "its structured result is larger than 512 KiB"),
        ({"bad": float("nan")}, "its structured result is not JSON"),
        ({"bad": "\ud800"}, "its structured result is not JSON"),
    ],
    ids=["missing", "not-a-dict", "too-large", "not-json", "lone-surrogate"],
)
def test_unusable_structured_result_fails_the_call(
    tmp_path: Path, structured: object, problem: str
) -> None:
    """The stub promises a value, so a call without a usable one fails, never text."""

    tools = _structured_tools(structured)
    code = "(outcome,) = await gather_settled(mcp__db__query(table='o'))\nstr(outcome)"

    events, _ = _run(tmp_path, tools, [_script(code)])

    result = _result(events)
    assert not result.is_error
    assert f"mcp__db__query failed: {problem}" in result.output
    assert _ended(events).nested_calls[0].is_error is False
    assert "1 failed" in result.output


def test_wrapped_result_is_unwrapped(tmp_path: Path) -> None:
    """A schema that only wraps `result`, as the MCP Python SDK writes, returns its value."""

    schema = {
        "type": "object",
        "properties": {"result": {"type": "array", "items": {"type": "integer"}}},
        "required": ["result"],
    }
    tools = _Tools(
        query=_McpTool("mcp__db__query", output_schema=schema, structured={"result": [1, 2]})
    )

    events, _ = _run(tmp_path, tools, [_script("sum(await mcp__db__query(table='o'))")])

    assert _result(events).output.startswith("3")


def test_wrapped_string_stays_text(tmp_path: Path) -> None:
    """The SDK gives every tool returning a string this schema; such tools keep text."""

    schema = {
        "type": "object",
        "properties": {"result": {"type": "string"}},
        "required": ["result"],
    }
    tools = _Tools(
        query=_McpTool(
            "mcp__db__query", reply="rows", output_schema=schema, structured={"result": "rows"}
        )
    )

    events, provider = _run(tmp_path, tools, [_script("(await mcp__db__query(table='o')).upper()")])

    assert _result(events).output.startswith("ROWS\n")
    description = next(t for t in provider.calls[0].tools if t.name == CODEMODE).description
    assert "structured result instead of text" not in description


@pytest.mark.parametrize(
    ("limits", "value"),
    [(None, None), (SCRIPT_RESULT_LIMITS, {"id": 7})],
    ids=["subagent", "script"],
)
def test_structured_result_only_for_scripts(limits: ResultLimits | None, value: object) -> None:
    """A subagent's calls go to a model, which reads text; only a script's carry the value."""

    tools = _Tools(lookup=_Tool("lookup", structured={"id": 7}))
    executor = _executor(tools, ToolApprovalPolicy.approve_all())

    async def run() -> NestedCallResult:
        call = ToolCall(call_id="nested-1", name="lookup", arguments={"table": "a"})
        return await executor.run_nested(call, result_limits=limits)

    assert anyio.run(run).value == value


def test_hostile_output_schema_leaves_other_tools(tmp_path: Path) -> None:
    """Keys that look like code, deep nesting and many fields still give valid stubs."""

    deep: dict[str, object] = {"type": "object", "properties": {}}
    node = deep
    for _ in range(40):
        child: dict[str, object] = {"type": "object", "properties": {}}
        node["properties"] = {"n": child}
        node = child
    schema = {
        "type": "object",
        "properties": {
            "a'] = 1\nimport os\n#": {"type": "string"},
            "deep": deep,
            **{
                f"f{index}": {"type": "object", "properties": {"x": {"type": "integer"}}}
                for index in range(100)
            },
        },
    }
    tools = _Tools(query=_McpTool("mcp__db__query", output_schema=schema, structured={}))

    events, _ = _run(tmp_path, tools, [_script("await lookup(table='a')")])

    assert _result(events).output.startswith("lookup:a\n")


def test_found_on_demand_returns_structured(tmp_path: Path) -> None:
    """A catalog tool called by name, found on demand, returns its typed value too."""

    tools = _structured_tools({"id": 7, "lines": []})

    events, _ = _run(
        tmp_path,
        tools,
        [_script("(await mcp__db__query(table='o'))['id']")],
        exposure="on_demand",
    )

    assert _result(events).output.startswith("7")


def test_unwrapped_without_result_fails(tmp_path: Path) -> None:
    schema = {
        "type": "object",
        "properties": {"result": {"type": "integer"}},
        "required": ["result"],
    }
    tools = _Tools(query=_McpTool("mcp__db__query", output_schema=schema, structured={"x": 1}))
    code = "(outcome,) = await gather_settled(mcp__db__query(table='o'))\nstr(outcome)"

    events, _ = _run(tmp_path, tools, [_script(code)])

    assert "its structured result has no `result` field" in _result(events).output


@pytest.mark.parametrize("exposure", ["direct", "on_demand"])
@pytest.mark.parametrize("presentation", ["direct_and_codemode", "codemode_only"])
def test_presentation_preserves_child_calls(
    tmp_path: Path, exposure: McpToolExposure, presentation: CodemodePresentation
) -> None:
    tools = _Tools()
    events, provider = _run(
        tmp_path,
        tools,
        [_script('await mcp__db__query(table="users")')],
        exposure=exposure,
        presentation=presentation,
    )
    names = {tool.name for tool in provider.calls[0].tools}
    script_tools = {CODEMODE, "tool_search", "tool_describe"}
    assert names == script_tools if presentation == "codemode_only" else names > script_tools
    assert not _result(events).is_error
    assert tools.query.calls == [{"table": "users"}]


@pytest.mark.parametrize("enabled", [False, True, None])
def test_presentation_falls_back(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, enabled: bool | None
) -> None:
    monkeypatch.setattr("wisp.coding.session.codemode_available", lambda: False)
    _, provider = _run(tmp_path, _Tools(), [], codemode=enabled, presentation="codemode_only")
    names = {tool.name for tool in provider.calls[0].tools}
    assert names == {"mcp__db__query", "mcp__db__drop", "lookup"}


@pytest.mark.parametrize("presentation", ["direct_and_codemode", "codemode_only"])
def test_presentation_defers_guidance(tmp_path: Path, presentation: CodemodePresentation) -> None:
    registry = ToolRegistry()
    tool = _Tool("lookup")
    registry.register(
        tool,
        prompt=ToolPromptMetadata(
            prompt_snippet="Use lookup before editing a table.",
            guidelines=("Use a scoped table lookup.",),
        ),
    )
    provider = ScriptedProvider(
        [
            tool_call_stream(
                ToolCall(call_id="describe", name="tool_describe", arguments={"name": "lookup"})
            ),
            _done(),
        ]
    )
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        codemode_presentation=presentation,
        subagents=True,
    )
    assert session.subagents_offered() is (presentation == "direct_and_codemode")

    async def run() -> list[WispEvent]:
        stats = await session.get_session_stats()
        events = [event async for event in session.run("go")]
        # Stats must count the exact model-facing schema set, including delegation.
        from wisp.agent.context_budget import estimate_context

        estimate = estimate_context(provider.calls[0].messages, provider.calls[0].tools)
        assert stats.context.estimate.tool_schema_tokens == estimate.tool_schema_tokens
        return events

    result = _result(anyio.run(run))
    assert not result.is_error
    assert "Use a scoped table lookup." in result.output
    assert "Use lookup before editing a table." in result.output
    prompt = "\n".join(message.content for message in provider.calls[0].messages)
    assert ("Use a scoped table lookup." in prompt) is (presentation == "direct_and_codemode")
    assert ("spawn_agent" in {tool.name for tool in provider.calls[0].tools}) is (
        presentation == "direct_and_codemode"
    )


@pytest.mark.parametrize("reserved", ["tool_search", "tool_describe"])
def test_reader_collision_keeps_schemas(tmp_path: Path, reserved: str) -> None:
    registry = ToolRegistry()
    registry.register(_Tool(reserved))
    registry.register(_Tool("lookup"), prompt=ToolPromptMetadata(prompt_snippet="Lookup guide."))
    provider = ScriptedProvider([_done()])
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        codemode_presentation="codemode_only",
        subagents=True,
    )
    assert session.codemode_offered()
    assert session.codemode_presentation_in_use() == "direct_and_codemode"
    assert session.subagents_offered()

    async def run() -> None:
        async for _ in session.run("go"):
            pass

    anyio.run(run)
    assert {tool.name for tool in provider.calls[0].tools} == {
        reserved,
        "lookup",
        "codemode",
        "spawn_agent",
    }
    prompt = "\n".join(message.content for message in provider.calls[0].messages)
    assert "Lookup guide." in prompt
    assert "Tool presentation is codemode-only" not in prompt
    description = next(
        tool.description for tool in provider.calls[0].tools if tool.name == CODEMODE
    )
    assert "script_receives" not in description and "schema_path" not in description


def test_codemode_only_prompt_lists_permitted_builtin_signatures(tmp_path: Path) -> None:
    from wisp.tools.shell.tool import BashTool

    tools = _Tools()
    registry = tools.registry()
    registry.register(_Tool("blocked"))
    registry.register(BashTool())
    registry.register(_Tool("a" * 580))
    provider = ScriptedProvider([_done()])
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=ToolPolicy.allow_tool_names(
            {"lookup", "bash", "a" * 580, "mcp__db__query", CODEMODE}
        ),
        codemode=True,
        codemode_presentation="codemode_only",
        mcp_tool_exposure="on_demand",
    )

    async def run() -> None:
        async for _ in session.run("go"):
            pass

    anyio.run(run)
    prompt = "\n".join(message.content for message in provider.calls[0].messages)
    assert "Built-in script functions in this run: lookup(table, limit?), bash(" in prompt
    assert "steps?" not in prompt
    assert "stop_on_failure?" not in prompt
    assert "mcp__db__query" not in prompt
    assert "blocked(" not in prompt

    direct_provider = ScriptedProvider([_done()])
    direct_session = CodingSession(
        provider=direct_provider,
        sessions=JsonlSessionStore(tmp_path / "sessions-direct"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=ToolPolicy.allow_tool_names({"lookup", "mcp__db__query", CODEMODE}),
        codemode=True,
        codemode_presentation="direct_and_codemode",
        mcp_tool_exposure="on_demand",
    )

    async def run_direct() -> None:
        async for _ in direct_session.run("go"):
            pass

    anyio.run(run_direct)
    direct_prompt = "\n".join(message.content for message in direct_provider.calls[0].messages)
    assert "Built-in script functions in this run:" not in direct_prompt


@pytest.mark.process
def test_bash_polls_run_concurrently_in_codemode(tmp_path: Path) -> None:
    """`asyncio.gather` over `bash(operation='poll')` runs polls concurrently."""

    import shlex
    import sys

    from wisp.tools.shell.supervisor import ProcessSupervisor
    from wisp.tools.shell.tool import BashTool

    supervisor = ProcessSupervisor(max_processes=4)
    bash = BashTool(supervisor)
    registry = ToolRegistry()
    registry.register(bash)
    gate = tmp_path / "release.flag"
    wait_script = (
        f"import pathlib, time; p = pathlib.Path({str(gate)!r}); "
        "deadline = time.monotonic() + 10\n"
        "while not p.exists() and time.monotonic() < deadline:\n"
        "    time.sleep(0.02)\n"
        "print('one')"
    )
    cmd1 = f"{shlex.quote(sys.executable)} -c {shlex.quote(wait_script)}"
    cmd2 = f"{shlex.quote(sys.executable)} -c \"print('two')\""
    touch_script = f"import pathlib; pathlib.Path({str(gate)!r}).write_text('go')"
    touch_cmd = f"{shlex.quote(sys.executable)} -c {shlex.quote(touch_script)}"
    code = (
        "import asyncio\n"
        f"p1_out = await bash(operation='start', command={cmd1!r}, yield_seconds=0)\n"
        f"p2_out = await bash(operation='start', command={cmd2!r}, yield_seconds=0)\n"
        "p1 = [line.split()[1] for line in p1_out.splitlines() if line.startswith('Process ')][0]\n"
        "p2 = [line.split()[1] for line in p2_out.splitlines() if line.startswith('Process ')][0]\n"
        "async def poll_second_and_release():\n"
        "    out = await bash(operation='poll', process_id=p2, until='exit', wait_seconds=5)\n"
        f"    await bash(command={touch_cmd!r})\n"
        "    return out\n"
        "r1, r2 = await asyncio.gather(\n"
        "    bash(operation='poll', process_id=p1, until='exit', wait_seconds=5),\n"
        "    poll_second_and_release(),\n"
        ")\n"
        "print(r1)\n"
        "print(r2)\n"
    )
    provider = ScriptedProvider([_script(code), _done()])
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path, protected_paths=()),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.approve_all(),
        codemode=True,
    )

    async def run() -> list[WispEvent]:
        try:
            return [event async for event in session.run("poll both")]
        finally:
            await supervisor.aclose()

    result = _result(anyio.run(run))
    assert not result.is_error
    assert "one" in result.output
    assert "two" in result.output


@pytest.mark.parametrize(
    ("invalid", "example", "expected"),
    [
        ("list(map(str, items))", "[str(x) for x in items]", ["0", "2"]),
        ("list(filter(None, items))", "[x for x in items if x]", [2]),
        ("getattr(row, 'id')", 'row.get("id")', 3),
        ("hasattr(row, 'id')", '"id" in row', True),
        ("vars(row)", "list(row.keys())", ["id"]),
        ("dir(row)", "list(row.keys())", ["id"]),
    ],
)
def test_monty_recovery_examples_run_in_the_checked_worker(
    invalid: str, example: str, expected: object
) -> None:
    setup = "items = [0, 2]\nrow = {'id': 3}\n"
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(), setup + invalid)
    message = str(failure.value)
    assert "error[unresolved-reference]" in message
    assert "main.py:3:" in message
    assert example in message
    assert json.loads(_run_tool(_tool(), setup + example).text.splitlines()[0]) == expected


def test_monty_import_recovery_keeps_the_module_and_explains_the_boundary() -> None:
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(), "import requests")
    message = str(failure.value)
    assert message.splitlines()[0] in {
        f"Script failed (type): error[{code}]: Cannot resolve imported module `requests`"
        for code in ("unresolved-import", "import-not-found")
    }
    assert "main.py:1:8" in message
    assert "Use exposed tools for external access." in message


def test_monty_recovery_ignores_unrelated_errors_with_builtin_names_in_source() -> None:
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(), "typo('map', 'filter', 'getattr')")
    message = str(failure.value)
    assert "typo" in message
    assert "Codemode hint" not in message


@pytest.mark.parametrize(
    ("code", "expected_hint"),
    [
        ("import lookup", "`lookup` is already a pre-bound async function; do not import it"),
        ("from functions import lookup", "There is no `tools` or `functions` module"),
        ("from tools import lookup", "There is no `tools` or `functions` module"),
        ("await asyncio.gather(lookup(table='a'))", "Add `import asyncio` at the top"),
        ("json.loads('{}')", "Add `import json` at the top"),
        ("re.findall('a', 'aa')", "Add `import re` at the top"),
        (
            "res = await lookup(table='a')\nres.get('id')",
            "This value is text (`str`), not a dict.",
        ),
        (
            "rows: list[dict[str, dict[str, str] | None]] = []\n"
            "filtered = [r for r in rows if r['owner'] is not None]\n"
            "[r['owner']['handle'] for r in filtered]",
            "This value can be `None`; narrow with `is not None` before indexing",
        ),
    ],
    ids=[
        "import-bound-tool",
        "import-functions",
        "import-tools",
        "missing-asyncio",
        "missing-json",
        "missing-re",
        "str-dict-get",
        "subscript-none",
    ],
)
def test_monty_targeted_type_hints(code: str, expected_hint: str) -> None:
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(tools=[_Tool("lookup")]), code)
    message = str(failure.value)
    assert "Codemode hint:" in message
    assert expected_hint in message


def test_monty_shadow_tool_assignment_hint() -> None:
    from wisp.tools.codemode.sandbox import _type_error_message

    bound_error = (
        "error[invalid-assignment]: Object of type `list[str]` is not assignable to "
        "`def lookup(*, table: str) -> str`\n --> main.py:1:1"
    )
    hinted = _type_error_message(bound_error, functions=("lookup",))
    assert "Codemode hint:" in hinted
    assert "`lookup` is a pre-bound tool function; do not assign to it" in hinted

    unmatched = _type_error_message(bound_error, functions=("other",))
    assert "Codemode hint:" not in unmatched


def test_monty_runtime_str_dict_and_list_dunder_hints() -> None:
    with pytest.raises(ToolError) as str_err:
        _run_tool(
            _tool(),
            "await store('k', 'plain')\nval = await load('k')\nval.get('id')",
        )
    assert "This value is text (`str`), not a dict." in str(str_err.value)

    with pytest.raises(ToolError) as dunder_err:
        _run_tool(_tool(), "[1, 2].__len__()")
    assert "Use len(value) instead of value.__len__()." in str(dunder_err.value)

    with pytest.raises(ToolError) as local_fn:
        _run_tool(_tool(), "def local_fn() -> int:\n    return 1\nlocal_fn = 'x'")
    assert "pre-bound tool function" not in str(local_fn.value)


def test_monty_guide_examples_run_in_the_checked_worker() -> None:
    code = """import asyncio
import collections
import itertools
import json
import math
import re
rows: list[dict[str, object]] = []
rows.append({"id": 2, "name": "Wisp"})
matches = [row for row in rows if row.get("id") == 3]
[next(iter(matches), None), json.loads("42"), math.ceil(1.2), re.findall("a", "cat")]
"""
    assert json.loads(_run_tool(_tool(), code).text.splitlines()[0]) == [None, 42, 2, ["a"]]


@pytest.mark.parametrize(
    ("expression", "line"),
    [
        ("next(x for x in [1])", 2),
        ("next((x for x in []), None)", 2),
        ("[item for item in next(xs for xs in [[1]])]", 2),
        ("def pick(next): return next()\nnext(x for x in [1])", 3),
        ("try:\n    next(x for x in [1])\nexcept ValueError: pass", 3),
        ("next(\n    (x for x in [1] if x),\n    0,\n)", 2),
    ],
)
def test_generator_preflight_prevents_earlier_tool_calls(expression: str, line: int) -> None:
    calls: list[str] = []

    async def record(name: str, arguments: object) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="ok")

    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(record), f"await query(table='a')\n{expression}")
    assert calls == []
    message = str(failure.value)
    assert "Script failed (type)" in message
    assert f"main.py:{line}:" in message
    assert "matches[0] if matches else None" in message
    assert "next(iter(matches), None)" in message
    assert "Calls made before it failed: No tool calls." in message


@pytest.mark.parametrize(
    "code",
    [
        "# next(x for x in [1])\n42",
        "note = 'next(x for x in [1])'\n42",
        "next(iter([x for x in [42]]), None)",
        "def next(xs):\n    return 42\nnext(x for x in [1])",
        "def pick(next):\n    return next(x for x in [1])\npick(lambda xs: 42)",
        "next(iter([1]))\ndef first(xs): return 42\n"
        "[next(x for x in [1]) for next in [first] if False]\n42",
        "[next(x for x in [1]) for _ in []]\n42",
        "try:\n    next(x for x in [1])\nexcept TypeError:\n    print(42)",
        "handler = TypeError\ntry: next(x for x in [1])\nexcept handler: print(42)",
        "ValueError = TypeError\ntry: next(x for x in [1])\nexcept ValueError: print(42)",
        "if False:\n    next(x for x in [1])\n42",
        "next(x for x in [1]) if False else 42",
        "42 or next(x for x in [1])",
        "def first(rows): return next(x for x in rows)\n"
        "try: print(first([1]))\nexcept TypeError: print(42)",
    ],
)
def test_generator_preflight_leaves_valid_scripts_alone(code: str) -> None:
    assert _run_tool(_tool(), code).text.splitlines()[0] == "42"


@pytest.mark.parametrize(
    "code", ["next(x for x in [1]", "next(x for x in [1])\nbreak", "return 1\nnext(x for x in [1])"]
)
def test_generator_preflight_defers_invalid_syntax_to_monty(code: str) -> None:
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(), code)
    assert "invalid-syntax" in str(failure.value)


def test_generator_preflight_defers_non_utf8_to_monty() -> None:
    with pytest.raises(ToolError, match="not valid UTF-8"):
        _run_tool(_tool(), "# \ud800 next for\n42")


def test_cancelled_generator_check_never_starts_a_tool(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[str] = []

    async def record(name: str, arguments: object) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="ok")

    async def run() -> None:
        started = anyio.Event()

        async def pending(*args: object, **kwargs: object) -> None:
            started.set()
            await anyio.sleep_forever()

        monkeypatch.setattr(anyio, "run_process", pending)
        with anyio.fail_after(5):
            async with anyio.create_task_group() as group:
                group.start_soon(
                    _tool(record).run,
                    {"code": "await query(table='a')\nnext(x for x in [1])"},
                    ToolContext(cwd=Path(".")),
                )
                await started.wait()
                group.cancel_scope.cancel()

    anyio.run(run)
    assert not calls


def test_indirect_generator_keeps_the_runtime_hint() -> None:
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(), "matches = (x for x in [1])\nnext(matches)")
    assert "Script failed (runtime)" in str(failure.value)
    assert "next(iter(matches), None)" in str(failure.value)


def test_generator_expression_with_next_gives_actionable_hint(tmp_path: Path) -> None:
    """`next(x for ...)` returns the Monty list hint while list indexing and `iter` succeed."""

    bad_events, _ = _run(
        tmp_path,
        _Tools(),
        [_script("next(x for x in [1, 2] if x == 2)")],
    )
    bad = _result(bad_events)
    assert bad.is_error
    assert "Script failed (type)" in bad.output
    assert "generator expressions evaluate as lists" in bad.output
    assert "[x for ...][0]" in bad.output
    assert "next(iter(matches), None)" in bad.output

    good_events, _ = _run(
        tmp_path,
        _Tools(),
        [_script("([x for x in [1, 2] if x == 2][0], next(iter([x for x in [1, 2] if x == 2])))")],
    )
    good = _result(good_events)
    assert not good.is_error
    assert "[2, 2]" in good.output


@pytest.mark.process
def test_bash_output_keeps_first_stdout_line_separate_for_scripts(tmp_path: Path) -> None:
    """The exit status header sits on its own line, so line 1 of stdout survives `splitlines()`."""

    import sys

    from wisp.tools.shell.supervisor import ProcessSupervisor
    from wisp.tools.shell.tool import BashTool

    supervisor = ProcessSupervisor(max_processes=2)
    bash = BashTool(supervisor)
    registry = ToolRegistry()
    registry.register(bash)
    cmd = f"{sys.executable} -c \"print('site/a.md'); print('site/b.md')\""
    code = (
        f"out = await bash(command={cmd!r})\n"
        "lines = [line for line in out.splitlines() if line.startswith('site/')]\n"
        "assert len(lines) == 2, out\n"
        "print(len(lines))\n"
    )
    provider = ScriptedProvider([_script(code), _done()])
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path, protected_paths=()),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.approve_all(),
        codemode=True,
    )

    async def run() -> list[WispEvent]:
        try:
            return [event async for event in session.run("check lines")]
        finally:
            await supervisor.aclose()

    result = _result(anyio.run(run))
    assert not result.is_error
    assert result.output.startswith("2\n")


def test_result_variants_preserve_typed_calls_and_failures(tmp_path: Path) -> None:
    class Query(_McpTool):
        async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
            self.calls.append(dict(arguments))
            if arguments["table"] == "bad":
                raise ToolError(
                    "No such table",
                    failure_code="invalid_arguments",
                    recovery_hint="Use inventory.",
                )
            return ToolResult(text="fallback", structured={"count": 7})

    query = Query(
        "mcp__db__query",
        output_schema={"type": "object", "properties": {"count": {"type": "integer"}}},
    )
    code = """bad=await result__mcp__db__query(table="bad")
good=await result__mcp__db__query(table="inventory")
[bad["ok"],bad["failure_code"],bad["retryable"],bad["recovery_hint"],good["ok"],good["value"]["count"]]"""
    events, _ = _run(tmp_path, _Tools(query=query), [_script(code)], exposure="on_demand")
    result = _result(events)
    assert result.output.startswith(
        '[false, "invalid_arguments", false, "Use inventory.", true, 7]'
    )
    assert query.calls == [{"table": "bad"}, {"table": "inventory"}]
    assert [c.name for c in _ended(events).nested_calls] == [query.name, query.name]
    assert "1 failed" in result.output


@pytest.mark.parametrize("exposure", ["auto", "direct"])
def test_script_proxy_points_to_the_named_function(
    tmp_path: Path, exposure: McpToolExposure
) -> None:
    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"
    tools.query.structured = {"count": 42}
    tools.query.output_schema = {"type": "object", "properties": {"count": {"type": "integer"}}}
    events, provider = _run(
        tmp_path,
        tools,
        [
            _script("await mcp_call(name='mcp__db__query', arguments={'table':'first'})"),
            _script("data = await mcp__db__query(table='second')\ndata['count']"),
        ],
        exposure=exposure,
    )

    refused, corrected = (event for event in events if isinstance(event, ToolResultReady))
    assert refused.is_error and "await mcp__db__query(" in refused.output
    (child,) = refused.nested_calls
    assert child.is_error and child.target is None and child.failure_code == "invalid_arguments"
    assert not corrected.is_error and corrected.output.startswith("42")
    assert tools.query.calls == [{"table": "second"}]
    assert not tools.drop.calls
    brief = next(tool.description for tool in provider.calls[0].tools if tool.name == CODEMODE)
    assert "invocation=function" in brief
    assert "mcp_call accepts only mcp__db__drop-rows." in brief


@pytest.mark.parametrize("exposure", ["direct", "on_demand"])
def test_proxy_recovery_hint_in_result_variant(tmp_path: Path, exposure: McpToolExposure) -> None:
    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"
    code = """r = await result__mcp_call(name="mcp__db__query", arguments={"table":"users"})
[r["ok"], r["retryable"], r["recovery_hint"]]"""
    events, _ = _run(
        tmp_path, tools, [_script(code)], presentation="codemode_only", exposure=exposure
    )
    ok, retryable, hint = json.loads(_result(events).output.splitlines()[0])
    assert not ok and retryable and "await mcp__db__query(" in hint
    assert "users" not in hint
    assert not tools.query.calls


@pytest.mark.parametrize("target", ["mcp__db__query", "lookup"])
def test_proxy_never_suggests_excluded_or_local_tools(tmp_path: Path, target: str) -> None:
    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"
    events, _ = _run(
        tmp_path,
        tools,
        [_script(f"await mcp_call(name='{target}', arguments={{'table':'private'}})")],
        policy=ToolPolicy.allow_tool_names({tools.drop.name, tools.lookup.name}),
    )
    refused = _result(events)
    assert refused.is_error and f"await {target}(" not in refused.output
    assert refused.nested_calls[0].failure_code == "policy_denied"
    assert not tools.query.calls and not tools.lookup.calls


def test_proxy_hint_grants_no_approval(tmp_path: Path) -> None:
    tools = _Tools()
    tools.query.name = "mcp__db__read-rows"
    events, _ = _run(
        tmp_path,
        tools,
        [
            _script("await mcp_call(name='mcp__db__drop', arguments={'table':'users'})"),
            _script("await mcp__db__drop(table='users')"),
        ],
    )
    refused, corrected = (event for event in events if isinstance(event, ToolResultReady))
    assert "await mcp__db__drop(" in refused.output
    assert corrected.nested_calls[0].failure_code == "approval_denied"
    assert not tools.drop.calls


@pytest.mark.parametrize("with_fallback", [True, False], ids=["mixed", "all-direct"])
def test_on_demand_script_proxy_points_to_named_function(
    tmp_path: Path, with_fallback: bool
) -> None:
    tools = _Tools()
    if with_fallback:
        tools.drop.name = "mcp__db__drop-rows"
    tools.query.structured = {"count": 42}
    tools.query.output_schema = {"type": "object", "properties": {"count": {"type": "integer"}}}
    events, _ = _run(
        tmp_path,
        tools,
        [
            _script("await mcp_call(name='mcp__db__query', arguments={'table':'first'})"),
            _script("data = await mcp__db__query(table='second')\ndata['count']"),
        ],
        exposure="on_demand",
    )

    refused, corrected = (event for event in events if isinstance(event, ToolResultReady))
    assert refused.is_error and "await mcp__db__query(" in refused.output
    (child,) = refused.nested_calls
    assert (child.is_error, child.target, child.failure_code) == (
        True,
        None,
        "invalid_arguments",
    )
    assert not corrected.is_error and corrected.output.startswith("42")
    assert tools.query.calls == [{"table": "second"}]
    assert not tools.drop.calls


def test_on_demand_direct_mcp_call_still_runs_named_tool(tmp_path: Path) -> None:
    tools = _Tools()
    events, _ = _run(
        tmp_path,
        tools,
        [
            tool_call_stream(
                ToolCall(
                    call_id="call-proxy",
                    name=MCP_CALL,
                    arguments={"name": "mcp__db__query", "arguments": {"table": "users"}},
                )
            )
        ],
        exposure="on_demand",
    )

    (called,) = (event for event in events if isinstance(event, ToolResultReady))
    assert (called.is_error, called.target, called.output) == (
        False,
        "mcp__db__query",
        "mcp__db__query:users",
    )
    assert tools.query.calls == [{"table": "users"}]


def test_result_variant_preserves_proxy_denial(tmp_path: Path) -> None:
    tools = _Tools()
    tools.drop.name = "mcp__db__drop-rows"
    code = """r=await result__mcp_call(name="mcp__db__drop-rows", arguments={"table":"users"})
[r["ok"],r["failure_code"],r["value"]]"""
    events, _ = _run(tmp_path, tools, [_script(code)], exposure="on_demand")
    assert _result(events).output.startswith('[false, "approval_denied", null]')
    assert not tools.drop.calls
    assert _ended(events).nested_calls[0].target == tools.drop.name


def test_result_variant_validates_before_any_side_effect() -> None:
    calls = []

    async def run(name: str, arguments: object) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="ran")

    with pytest.raises(ToolError, match="type"):
        _run_tool(_tool(run), "await query(table='a')\nawait result__query(table=123)")
    assert not calls


def test_result_variant_preserves_custom_name() -> None:
    tool = _tool(tools=[_Tool("query"), _Tool("result__query")])
    assert "result2__" in tool.description
    result = _run_tool(
        tool, "[await result__query(table='one'), (await result2__query(table='two'))['value']]"
    )
    assert json.loads(result.text.splitlines()[0]) == [
        "result__query:{'table': 'one'}",
        "query:{'table': 'two'}",
    ]


def test_result_variant_incomplete_and_missing_structure() -> None:
    async def partial(name: str, arguments: object) -> NestedCallResult:
        return NestedCallResult(text="prefix", incomplete=True)

    tool = _tool(partial, tools=[_Tool("query"), _Tool("typed", output_schema={"type": "object"})])
    result = _run_tool(tool, "[await result__query(table='a'),await result__typed(table='a')]")
    text, missing = json.loads(result.text.splitlines()[0])
    assert text["incomplete"] and text["value"].endswith(INCOMPLETE_MARKER)
    assert not missing["ok"] and missing["failure_code"] == "invalid_result"
    assert "no structured result" in missing["error"]


@pytest.mark.parametrize("field", ["workflow_runs", "result"])
def test_preview_example_runs_in_monty(field: str) -> None:
    schema = {
        "type": "object",
        "properties": {field: {"type": "array", "items": {"type": "integer"}}},
        "required": [field],
    }

    async def records(name: str, arguments: object) -> NestedCallResult:
        return NestedCallResult(text="unused", value={field: [1, 2, 3, 4]})

    tool = _tool(records, tools=[_Tool("query", output_schema=schema)])
    preview = "data[:3]" if field == "result" else 'data["workflow_runs"][:3]'
    assert preview in tool.description
    result = _run_tool(tool, f"data = await query(table='a')\n{preview}")
    assert json.loads(result.text.splitlines()[0]) == [1, 2, 3]


def test_text_only_script_handles_non_json_without_replaying_tool(tmp_path: Path) -> None:
    tools = _Tools()
    tools.query.reply = "issues:\n -\n  id: sample\n"
    events, provider = _run(
        tmp_path,
        tools,
        [
            _script(
                "import json\n"
                "text = await mcp__db__query(table='issues')\n"
                "try:\n    json.loads(text)\n"
                "except ValueError:\n    print(text.startswith('issues:'))"
            )
        ],
    )
    result = _result(events)
    assert not result.is_error and "True" in result.output, result.output
    assert tools.query.calls == [{"table": "issues"}]
    description = next(
        tool.description for tool in provider.calls[0].tools if tool.name == CODEMODE
    )
    assert "json.loads" in description and "schema_path" in description


def test_text_only_json_decode_failure_explains_recovery(tmp_path: Path) -> None:
    tools = _Tools()
    tools.query.reply = "issues:\n -\n  id: sample\n"
    events, _ = _run(
        tmp_path, tools, [_script("import json\njson.loads(await mcp__db__query(table='issues'))")]
    )
    result = _result(events)
    assert result.is_error
    assert "json.JSONDecodeError" in result.output and "except ValueError" in result.output
    assert tools.query.calls == [{"table": "issues"}]
    assert "sample" not in result.output


def test_bad_schema_pointer_explains_text_result_in_script(tmp_path: Path) -> None:
    tools = _Tools()
    events, _ = _run(
        tmp_path,
        tools,
        [
            _script(
                "await tool_describe(name='mcp__db__query',schema_path='/output_schema/properties')"
            )
        ],
    )
    result = _result(events)
    assert result.is_error and "no output schema" in result.output
    assert result.nested_calls[0].failure_code == "invalid_arguments"
    assert not tools.query.calls


def test_typed_container_variables_pass() -> None:
    seen: list[tuple[str, dict[str, object]]] = []

    async def record(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        seen.append((name, dict(arguments)))
        return NestedCallResult(text="ok", value={"id": "HY-1", "title": "Fix"})

    input_schema: ToolInputSchema = {
        "type": "object",
        "properties": {
            "query_filter": {"type": "object"},
            "ids": {"type": "array", "items": {"type": "string"}},
            "edits": {"type": "array", "items": {"type": "object"}},
        },
        "required": ["query_filter"],
    }
    output_schema: dict[str, object] = {
        "type": "object",
        "properties": {"id": {"type": "string"}, "title": {"type": "string"}},
        "required": ["id", "title"],
    }
    tool = _tool(
        record,
        tools=[_Tool("search", input_schema=input_schema, output_schema=output_schema)],
    )
    code = (
        'flt = {"status": {"$not": "Done"}}\n'
        'ids = ["a", "b"]\n'
        'edits = [{"old_text": "x", "new_text": "y"}]\n'
        "row = await search(query_filter=flt, ids=ids, edits=edits)\n"
        "await search(query_filter=row)\n"
        'row["id"]'
    )
    result = _run_tool(tool, code)
    assert result.text.splitlines()[0] == "HY-1"
    assert seen == [
        (
            "search",
            {
                "query_filter": {"status": {"$not": "Done"}},
                "ids": ["a", "b"],
                "edits": [{"old_text": "x", "new_text": "y"}],
            },
        ),
        ("search", {"query_filter": {"id": "HY-1", "title": "Fix"}}),
    ]


@pytest.mark.parametrize(
    "code",
    [
        'await search(query_filter={}, ids="not-a-list")',
        'await search(query_filter=["not-a-dict"])',
    ],
    ids=["str-for-array", "list-for-object"],
)
def test_wrong_container_kind_rejected(code: str) -> None:
    calls: list[str] = []

    async def record(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="ok")

    input_schema: ToolInputSchema = {
        "type": "object",
        "properties": {
            "query_filter": {"type": "object"},
            "ids": {"type": "array"},
        },
        "required": ["query_filter"],
    }
    tool = _tool(record, tools=[_Tool("search", input_schema=input_schema)])
    with pytest.raises(ToolError, match=r"Script failed \(type\)"):
        _run_tool(tool, code)
    assert calls == []


@pytest.mark.parametrize(
    ("prop_schema", "code", "should_pass"),
    [
        ({"type": "integer"}, "await probe()", True),
        ({"type": "integer"}, "await probe(value=None)", False),
        ({"type": "string"}, "await probe(value=None)", False),
        ({"type": "object"}, "await probe(value=None)", False),
        ({"type": "array"}, "await probe(value=None)", False),
        ({"type": ["integer", "null"]}, "await probe(value=None)", True),
        ({"type": ["integer", "null"]}, "await probe(value=3)", True),
        ({"type": ["object", "null"]}, "await probe(value=None)", True),
        ({"type": ["array", "null"]}, "await probe(value=None)", True),
        ({"type": "null"}, "await probe(value=None)", True),
        ({"type": "string", "nullable": True}, "await probe(value=None)", True),
        ({"type": ["string", "null"], "nullable": True}, "await probe(value=None)", True),
        ({"type": ["string", "integer"]}, "await probe(value=None)", False),
        ({"type": ["string", "integer"]}, "await probe(value=3)", True),
        ({"anyOf": [{"type": "string"}, {"type": "null"}]}, "await probe(value=None)", True),
        ({"anyOf": [{"type": "string"}, {"type": "null"}]}, "await probe(value='ok')", True),
        ({"anyOf": [{"type": "string"}, {"type": "null"}]}, "await probe(value=3)", False),
        ({"anyOf": [{"type": "string"}, {"type": "integer"}]}, "await probe(value=None)", False),
        ({}, "await probe(value=None)", True),
    ],
    ids=[
        "omitted-optional",
        "non-nullable-int-none",
        "non-nullable-str-none",
        "non-nullable-obj-none",
        "non-nullable-arr-none",
        "union-null-int-none",
        "union-null-int-value",
        "union-null-obj-none",
        "union-null-arr-none",
        "explicit-null",
        "openapi-nullable-none",
        "duplicate-null-union-nullable",
        "union-non-null-none",
        "union-non-null-value",
        "anyof-null-none",
        "anyof-null-value",
        "anyof-null-wrong-type",
        "anyof-non-null-none",
        "untyped-schema-none",
    ],
)
def test_optional_none_matches_nullability(
    prop_schema: dict[str, object], code: str, should_pass: bool
) -> None:
    seen: list[dict[str, object]] = []

    async def record(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        seen.append(dict(arguments))
        return NestedCallResult(text="ok")

    schema: ToolInputSchema = {"type": "object", "properties": {"value": prop_schema}}
    tool = _tool(record, tools=[_Tool("probe", input_schema=schema)])
    if should_pass:
        assert _run_tool(tool, code).text.splitlines()[0] == "ok"
        assert len(seen) == 1
    else:
        with pytest.raises(ToolError, match=r"Script failed \(type\)"):
            _run_tool(tool, code)
        assert seen == []


def test_discovery_rejects_none_before_running(tmp_path: Path) -> None:
    tools = _Tools()
    events, _ = _run(tmp_path, tools, [_script("await tool_search(query='db', limit=None)")])
    result = _result(events)
    assert result.is_error and "Script failed (type)" in result.output
    assert result.nested_calls == ()


@pytest.mark.parametrize(
    ("schema", "code", "expected"),
    [
        (
            {
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "additionalProperties": True,
            },
            'await extra(a="x", b=1)',
            {"a": "x", "b": 1},
        ),
        (
            {
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "additionalProperties": {"type": "string"},
            },
            'await extra(a="x", b="y")',
            {"a": "x", "b": "y"},
        ),
        (
            {
                "type": "object",
                "properties": {},
                "additionalProperties": True,
            },
            'await extra(dynamic="ok")',
            {"dynamic": "ok"},
        ),
        (
            {
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "patternProperties": {"^x_": {"type": "integer"}},
            },
            'await extra(a="x", x_count=2)',
            {"a": "x", "x_count": 2},
        ),
        (
            {
                "type": "object",
                "properties": {"kwargs": {"type": "string"}},
                "additionalProperties": True,
            },
            'await extra(kwargs="k", other=True)',
            {"kwargs": "k", "other": True},
        ),
    ],
    ids=[
        "additional-true",
        "additional-schema",
        "empty-open-object",
        "pattern-properties",
        "kwargs-name-collision",
    ],
)
def test_open_input_schema_accepts_extra_args(
    schema: ToolInputSchema, code: str, expected: dict[str, object]
) -> None:
    seen: list[dict[str, object]] = []

    async def record(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        seen.append(dict(arguments))
        return NestedCallResult(text="ok")

    tool = _tool(record, tools=[_Tool("extra", input_schema=schema)])
    assert _run_tool(tool, code).text.splitlines()[0] == "ok"
    assert seen == [expected]


@pytest.mark.parametrize(
    "schema",
    [
        {"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": False},
        {
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "additionalProperties": False,
            "patternProperties": {},
        },
        {
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "patternProperties": None,
        },
    ],
    ids=["additional-false", "empty-pattern-properties", "null-pattern-properties"],
)
def test_closed_input_schema_rejects_extra_args(schema: ToolInputSchema) -> None:
    calls: list[str] = []

    async def record(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="ok")

    tool = _tool(record, tools=[_Tool("closed", input_schema=schema)])
    with pytest.raises(ToolError, match=r"Script failed \(type\)"):
        _run_tool(tool, 'await closed(a="x", typo=1)')
    assert calls == []


def test_mapping_tool_name_does_not_shadow_stub_import() -> None:
    calls: list[str] = []

    async def record(name: str, arguments: Mapping[str, object]) -> NestedCallResult:
        calls.append(name)
        return NestedCallResult(text="ok")

    obj_schema: ToolInputSchema = {"type": "object", "properties": {"obj": {"type": "object"}}}
    tool = _tool(
        record,
        tools=[
            _Tool("other", input_schema=obj_schema),
            _Tool("Mapping", input_schema={"type": "object", "properties": {}}),
        ],
    )
    assert _run_tool(tool, 'd = {"a": "b"}\nawait other(obj=d)').text.splitlines()[0] == "ok"
    with pytest.raises(ToolError, match=r"Script failed \(type\)"):
        _run_tool(tool, 'await other(obj="not-a-dict")')
    assert calls == ["other"]


def test_generator_preflight_skips_worker_startup(monkeypatch: pytest.MonkeyPatch) -> None:
    import pydantic_monty

    def fail_startup(*args: object, **kwargs: object) -> object:
        raise AssertionError("Monty worker should not start when generator preflight rejects")

    monkeypatch.setattr(pydantic_monty, "AsyncMonty", fail_startup)
    with pytest.raises(ToolError) as failure:
        _run_tool(_tool(), "next(x for x in [1])")
    assert "Script failed (type)" in str(failure.value)
    assert "generator-not-iterator" in str(failure.value)
