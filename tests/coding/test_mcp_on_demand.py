"""On-demand MCP exposure: the proxy reaches nothing a direct call could not.

These tests drive a real `CodingSession` with fake MCP tools and a scripted model.
Each one pins a way `mcp_call` could otherwise reach a tool or skip an approval
that direct mode would not allow.
"""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass, field
from pathlib import Path

import anyio
import pytest

from tests.agent.loop.support import tool_call_stream
from wisp.agent.context_budget import tool_schema_tokens
from wisp.coding.session import CodingSession, _HarnessLoopState
from wisp.coding.tool_execution import ConfiguredToolExecutor
from wisp.events import (
    AgentMode,
    AgentStarted,
    ToolApprovalRequested,
    ToolExecutionEnded,
    ToolExecutionStarted,
    ToolResultReady,
    WispEvent,
)
from wisp.mcp.config import AUTO_ON_DEMAND_SCHEMA_TOKENS
from wisp.mcp.discovery import MCP_CALL, MCP_DESCRIBE, MCP_SEARCH, McpCatalog
from wisp.providers.base import ToolSpec
from wisp.providers.events import (
    ProviderEvent,
    ProviderResponseCompleted,
    ProviderResponseStarted,
    ToolCall,
)
from wisp.providers.fake import ScriptedProvider
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tool_types import ToolSafety
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.base import ToolArguments, ToolExecutionMetadata, ToolInputSchema
from wisp.tools.context import ToolContext
from wisp.tools.policy import ToolPolicy
from wisp.tools.result import ToolResult

_SCHEMA: ToolInputSchema = {
    "type": "object",
    "properties": {"table": {"type": "string"}, "limit": {"type": "integer"}},
    "required": ["table"],
}


@dataclass
class _FakeMcpTool:
    name: str
    description: str
    safety: ToolSafety
    server_name: str = "db"
    input_schema: ToolInputSchema = field(default_factory=lambda: dict(_SCHEMA))
    calls: list[dict[str, object]] = field(default_factory=list)

    @property
    def remote_name(self) -> str:
        return self.name.rsplit("__", 1)[-1]

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        self.calls.append(dict(arguments))
        return ToolResult(text=f"ran {self.name}")


@dataclass
class _Builtin:
    name: str = "bash"
    description: str = "Run a command."
    input_schema: ToolInputSchema = field(default_factory=lambda: {"type": "object"})
    safety: ToolSafety = "command"
    calls: int = 0

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        self.calls += 1
        return ToolResult(text="ran bash")


@dataclass
class _Tools:
    query: _FakeMcpTool = field(
        default_factory=lambda: _FakeMcpTool(
            "mcp__db__query", "MCP server db: Query a table.", "read"
        )
    )
    drop: _FakeMcpTool = field(
        default_factory=lambda: _FakeMcpTool(
            "mcp__db__drop_table", "MCP server db: Drop a table.", "command"
        )
    )
    bash: _Builtin = field(default_factory=_Builtin)

    def registry(self) -> ToolRegistry:
        registry = ToolRegistry()
        for tool in (self.bash, self.query, self.drop):
            registry.register(tool)
        return registry


def _call(tool: str, **arguments: object) -> list[ProviderEvent]:
    return tool_call_stream(ToolCall(call_id=f"call-{tool}", name=tool, arguments=arguments))


def _done() -> list[ProviderEvent]:
    return [ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]


def _run(
    tmp_path: Path,
    tools: _Tools,
    streams: Sequence[list[ProviderEvent]],
    *,
    approval: ToolApprovalPolicy | None = None,
    mode: AgentMode = "build",
    exposure: str = "on_demand",
    policy: ToolPolicy | None = None,
    explicit_tools: bool = False,
    operation_tool_names: frozenset[str] | None = None,
) -> tuple[list[WispEvent], ScriptedProvider]:
    provider = ScriptedProvider([*streams, _done()])
    registry = tools.registry()
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        # Explicit specs are not filtered by the session policy; the executor is.
        tools=registry.specs() if explicit_tools else None,
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=policy or ToolPolicy.allow_all_tools(),
        tool_approval_policy=approval or ToolApprovalPolicy.require_approval(),
        mcp_tool_exposure=exposure,  # type: ignore[arg-type]
        mode=mode,
        # These tests pin the discovery tools; codemode, offered with them by
        # default, has its own tests.
        codemode=False,
    )

    async def collect() -> list[WispEvent]:
        return [
            event async for event in session.run("go", operation_tool_names=operation_tool_names)
        ]

    return anyio.run(collect), provider


def _results(events: Sequence[WispEvent]) -> list[ToolResultReady]:
    return [event for event in events if isinstance(event, ToolResultReady)]


def test_offers_discovery_instead_of_mcp_tools(tmp_path: Path) -> None:
    events, provider = _run(tmp_path, _Tools(), [])

    offered = [tool.name for tool in provider.calls[0].tools]
    assert offered == ["bash", MCP_SEARCH, MCP_DESCRIBE, MCP_CALL]
    (started,) = [event for event in events if isinstance(event, AgentStarted)]
    assert started.setup is not None and list(started.setup.tool_names) == offered
    system = "\n".join(message.content for message in provider.calls[0].messages)
    assert "Drop a table" not in system and "db (2 tools)" in system


def test_discovery_readers_are_parallel_safe(tmp_path: Path) -> None:
    tools = _Tools()
    registry = tools.registry()
    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure="on_demand",
        codemode=False,
    )

    session._apply_mcp_exposure(registry.specs(), registry)  # noqa: SLF001

    assert registry.execution_metadata_for(MCP_SEARCH).parallel_safe is True
    assert registry.execution_metadata_for(MCP_DESCRIBE).parallel_safe is True
    assert registry.execution_metadata_for(MCP_CALL).parallel_safe is False


def _sized_catalog(tokens: int) -> _Tools:
    """Tools whose two MCP schemas come to exactly ``tokens`` estimated tokens."""

    tools = _Tools()
    base = tools.query.description
    padding = 0
    while (
        size := sum(
            tool_schema_tokens(ToolSpec.from_tool(tool)) for tool in (tools.query, tools.drop)
        )
    ) < tokens:
        padding += 1
        tools.query.description = base + "x" * padding
    assert size == tokens
    return tools


@pytest.mark.parametrize(
    ("tokens", "on_demand"),
    [(AUTO_ON_DEMAND_SCHEMA_TOKENS - 1, False), (AUTO_ON_DEMAND_SCHEMA_TOKENS, True)],
    ids=["below-threshold", "at-threshold"],
)
def test_auto_follows_catalog_size(tmp_path: Path, tokens: int, on_demand: bool) -> None:
    _, provider = _run(tmp_path, _sized_catalog(tokens), [], exposure="auto")

    offered = [tool.name for tool in provider.calls[0].tools]
    assert offered == (
        ["bash", MCP_SEARCH, MCP_DESCRIBE, MCP_CALL]
        if on_demand
        else ["bash", "mcp__db__query", "mcp__db__drop_table"]
    )


@pytest.mark.parametrize(("mode", "on_demand"), [("build", True), ("plan", False)])
def test_auto_judges_the_run_catalog(tmp_path: Path, mode: AgentMode, on_demand: bool) -> None:
    # The large tool is a command tool, which plan mode leaves out of the catalog.
    tools = _Tools()
    tools.drop.description += " " + "x" * 10_000

    _, provider = _run(tmp_path, tools, [], exposure="auto", mode=mode)

    offered = [tool.name for tool in provider.calls[0].tools]
    assert (MCP_SEARCH in offered) is on_demand
    assert ("mcp__db__query" in offered) is not on_demand


def test_direct_mode_unchanged(tmp_path: Path) -> None:
    events, provider = _run(
        tmp_path, _Tools(), [_call("mcp__db__query", table="t")], exposure="direct"
    )

    assert [tool.name for tool in provider.calls[0].tools] == [
        "bash",
        "mcp__db__query",
        "mcp__db__drop_table",
    ]
    (result,) = _results(events)
    assert (result.name, result.target, result.is_error) == ("mcp__db__query", None, False)


def test_proxied_call_runs_target(tmp_path: Path) -> None:
    tools = _Tools()

    events, _ = _run(
        tmp_path,
        tools,
        [_call(MCP_CALL, name="mcp__db__query", arguments={"table": "users", "limit": 2})],
    )

    (started,) = [event for event in events if isinstance(event, ToolExecutionStarted)]
    (result,) = _results(events)
    assert (started.name, started.target) == (MCP_CALL, "mcp__db__query")
    assert (result.name, result.target, result.output) == (
        MCP_CALL,
        "mcp__db__query",
        "ran mcp__db__query",
    )
    assert tools.query.calls == [{"table": "users", "limit": 2}]


@pytest.mark.parametrize(
    ("exposure", "tool", "arguments", "target"),
    [
        ("on_demand", MCP_CALL, {"name": "mcp__db__query", "arguments": {}}, "mcp__db__query"),
        ("direct", "mcp__db__query", {}, None),
    ],
    ids=["proxied", "direct"],
)
def test_saved_result_keeps_target(
    tmp_path: Path, exposure: str, tool: str, arguments: dict[str, object], target: str | None
) -> None:
    _run(tmp_path, _Tools(), [_call(tool, **arguments)], exposure=exposure)

    session = JsonlSessionStore(tmp_path / "sessions").latest()
    (saved,) = [
        message for message in session.read_message_page().messages if message.role == "tool"
    ]
    assert saved.tool_name == tool
    assert saved.tool_result is not None and saved.tool_result.target == target


@pytest.mark.parametrize(
    ("name", "failure_code"),
    [
        ("bash", "policy_denied"),
        (MCP_CALL, "policy_denied"),
        (MCP_SEARCH, "policy_denied"),
        ("mcp__db__missing", "unknown_tool"),
    ],
    ids=["builtin", "recursion", "discovery-tool", "unknown"],
)
def test_proxy_refuses_non_catalog_targets(tmp_path: Path, name: str, failure_code: str) -> None:
    tools = _Tools()

    events, _ = _run(tmp_path, tools, [_call(MCP_CALL, name=name, arguments={})])

    (result,) = _results(events)
    assert (result.is_error, result.failure_code, result.target) == (True, failure_code, None)
    assert tools.bash.calls == 0
    assert not [event for event in events if isinstance(event, ToolApprovalRequested)]


def test_plan_mode_hides_command_targets(tmp_path: Path) -> None:
    tools = _Tools()
    streams = [
        _call(MCP_SEARCH, query="drop table"),
        _call(MCP_CALL, name="mcp__db__drop_table", arguments={"table": "users"}),
    ]

    events, provider = _run(tmp_path, tools, streams, mode="plan")

    search, refused = _results(events)
    assert "mcp__db__drop_table" not in search.output
    assert (refused.failure_code, tools.drop.calls) == ("policy_denied", [])
    assert MCP_CALL in [tool.name for tool in provider.calls[0].tools]


def test_command_target_asks_approval(tmp_path: Path) -> None:
    tools = _Tools()

    events, _ = _run(
        tmp_path,
        tools,
        [_call(MCP_CALL, name="mcp__db__drop_table", arguments={"table": "users"})],
    )

    (request,) = [event for event in events if isinstance(event, ToolApprovalRequested)]
    assert (request.name, request.target, request.safety) == (
        MCP_CALL,
        "mcp__db__drop_table",
        "command",
    )
    assert request.arguments == {"name": "mcp__db__drop_table", "arguments": {"table": "users"}}
    (result,) = _results(events)
    assert (result.failure_code, tools.drop.calls) == ("approval_denied", [])


@pytest.mark.parametrize(
    ("granted", "ran"), [("mcp__db__drop_table", True), (MCP_CALL, False)], ids=["target", "proxy"]
)
def test_grants_follow_target(tmp_path: Path, granted: str, ran: bool) -> None:
    tools = _Tools()

    _run(
        tmp_path,
        tools,
        [_call(MCP_CALL, name="mcp__db__drop_table", arguments={"table": "users"})],
        approval=ToolApprovalPolicy.approve_tool_names({granted}),
    )

    assert bool(tools.drop.calls) is ran


@pytest.mark.parametrize("arguments", [{}, "users"], ids=["missing", "not-object"])
def test_bad_arguments_fail_before_approval(tmp_path: Path, arguments: object) -> None:
    tools = _Tools()

    events, _ = _run(
        tmp_path, tools, [_call(MCP_CALL, name="mcp__db__drop_table", arguments=arguments)]
    )

    (result,) = _results(events)
    assert (result.failure_code, result.retryable) == ("invalid_arguments", True)
    assert not [event for event in events if isinstance(event, ToolApprovalRequested)]
    assert tools.drop.calls == []


def test_existing_discovery_name_keeps_direct(tmp_path: Path) -> None:
    tools = _Tools()
    tools.bash.name = MCP_SEARCH

    _events, provider = _run(tmp_path, tools, [])

    assert [tool.name for tool in provider.calls[0].tools] == [
        MCP_SEARCH,
        "mcp__db__query",
        "mcp__db__drop_table",
    ]


@pytest.mark.parametrize("parallel_safe", [True, False])
def test_scheduling_follows_target(parallel_safe: bool, tmp_path: Path) -> None:
    tools = _Tools()
    registry = tools.registry()
    registry.register(tools.query, execution=ToolExecutionMetadata(parallel_safe=parallel_safe))
    registry.register(tools.bash, execution=ToolExecutionMetadata(parallel_safe=not parallel_safe))
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_catalog=McpCatalog.from_tools([tools.query]),
    )
    call = ToolCall(
        call_id="c",
        name=MCP_CALL,
        arguments={"name": "mcp__db__query", "arguments": {"table": "t"}},
    )

    async def prepared() -> bool:
        async for event in executor.prepare(call):
            if hasattr(event, "parallel_safe"):
                return bool(event.parallel_safe)
        raise AssertionError("no prepared execution")

    assert anyio.run(prepared) is parallel_safe


@pytest.mark.parametrize(
    ("name", "target", "unsafe"),
    [
        (MCP_CALL, "mcp__db__drop_table", True),
        (MCP_CALL, "mcp__db__query", False),
        (MCP_CALL, None, False),
        (MCP_SEARCH, None, False),
        (MCP_DESCRIBE, None, False),
        ("tool_search", None, False),
        ("tool_describe", None, False),
    ],
    ids=[
        "command-target",
        "read-target",
        "unresolved",
        "search",
        "describe",
        "unified-search",
        "unified-describe",
    ],
)
def test_overflow_retry_judges_target(
    tmp_path: Path, name: str, target: str | None, unsafe: bool
) -> None:

    tools = _Tools()
    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
    )
    marked: list[bool] = []

    class _Compaction:
        recovered_from_overflow = False

        def unsafe_tool_ran(self) -> None:
            marked.append(True)

    state = _HarnessLoopState()
    for event in (
        ToolExecutionStarted(call_id="c", name=name, target=target, arguments={}),
        ToolExecutionEnded(call_id="c", name=name, target=target, output="", is_error=False),
    ):
        state.observe(
            event,
            compaction=_Compaction(),  # type: ignore[arg-type]
            tool_is_unsafe=session._tool_is_unsafe,  # noqa: SLF001
        )

    assert bool(marked) is unsafe


def test_policy_still_blocks_explicit_builtins(tmp_path: Path) -> None:
    tools = _Tools()

    events, _ = _run(
        tmp_path,
        tools,
        [_call("bash", command="rm -rf /")],
        policy=ToolPolicy.allow_read_tools(),
        explicit_tools=True,
    )

    (result,) = _results(events)
    assert (result.failure_code, tools.bash.calls) == ("policy_denied", 0)


def test_tool_selection_limits_catalog(tmp_path: Path) -> None:
    tools = _Tools()
    streams = [
        _call(MCP_SEARCH, query="table"),
        _call(MCP_CALL, name="mcp__db__drop_table", arguments={"table": "users"}),
    ]

    events, _ = _run(
        tmp_path,
        tools,
        streams,
        policy=ToolPolicy.allow_tool_names({"bash", "mcp__db__query"}),
        approval=ToolApprovalPolicy.approve_all(),
    )

    search, refused = _results(events)
    assert "mcp__db__query" in search.output and "drop_table" not in search.output
    assert (refused.failure_code, tools.drop.calls) == ("policy_denied", [])


def test_operation_limit_leaves_out_discovery(tmp_path: Path) -> None:
    _events, provider = _run(tmp_path, _Tools(), [], operation_tool_names=frozenset({"bash"}))

    assert [tool.name for tool in provider.calls[0].tools] == ["bash"]


@pytest.mark.parametrize(
    ("tool", "ran"), [("mcp__db__query", True), ("mcp__db__drop_table", False)]
)
def test_direct_calls_keep_gates(tmp_path: Path, tool: str, ran: bool) -> None:
    tools = _Tools()
    target = tools.query if ran else tools.drop

    events, _ = _run(tmp_path, tools, [_call(tool, table="users")])

    (result,) = _results(events)
    assert bool(target.calls) is ran and result.target is None
    assert result.failure_code == (None if ran else "approval_denied")


def test_older_draft_types_do_not_crash(tmp_path: Path) -> None:
    tools = _Tools()
    tools.query.input_schema = {
        "$schema": "http://json-schema.org/draft-03/schema#",
        "properties": {"table": {"type": [{"type": "string"}, "string"]}},
        "required": [["table"], "table"],
    }

    events, _ = _run(
        tmp_path, tools, [_call(MCP_CALL, name="mcp__db__query", arguments={"table": "t"})]
    )

    (result,) = _results(events)
    assert (result.is_error, tools.query.calls) == (False, [{"table": "t"}])


def test_registered_tool_named_like_discovery_keeps_its_safety(tmp_path: Path) -> None:
    tools = _Tools()
    tools.bash.name = MCP_CALL  # a user's own command tool, so the run stays direct
    session = CodingSession(
        provider=ScriptedProvider([]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
    )

    assert session._tool_is_unsafe(MCP_CALL) is True  # noqa: SLF001
    assert session._tool_is_unsafe(MCP_SEARCH) is False  # noqa: SLF001


def test_argument_hints_follow_only_the_active_session(tmp_path: Path) -> None:
    from mcp.types import CallToolResult, TextContent

    from tests.mcp.test_tool import ScriptedMcpClient, _definition, _server
    from wisp.mcp.tool import adapt_mcp_tool

    error = "Unsupported filter field $.id. Filterable fields: status"
    client = ScriptedMcpClient(
        CallToolResult(isError=True, content=[TextContent(type="text", text=error)])
    )
    tool = adapt_mcp_tool(server=_server(), tool=_definition("ListIssues"), client=client)
    registry = ToolRegistry()
    registry.register(tool)
    describe = _call(MCP_DESCRIBE, name=tool.name)
    provider = ScriptedProvider(
        [
            _call(MCP_CALL, name=tool.name, arguments={"filter": {"id": "example"}}),
            _done(),
            describe,
            _done(),
            _call(MCP_DESCRIBE, name=tool.name),
            _done(),
        ]
    )
    store = JsonlSessionStore(tmp_path / "sessions")
    agent = CodingSession(
        provider=provider,
        sessions=store,
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_tool_exposure="on_demand",
        codemode=False,
    )

    async def scenario() -> None:
        session = store.create()
        failed = [
            e
            async for e in agent.run("query", session=session)
            if isinstance(e, ToolExecutionEnded)
        ]
        assert failed[0].failure_code == "invalid_arguments"
        assert not failed[0].retryable
        assert "by ID" in (failed[0].recovery_hint or "")
        assert "Recovery:" in failed[0].output
        same = _results([e async for e in agent.run("describe", session=session)])
        other = _results([e async for e in agent.run("describe", session=store.create())])
        assert "by ID" in same[0].output
        assert "by ID" not in other[0].output
        assert len(client.calls) == 1

    anyio.run(scenario)
