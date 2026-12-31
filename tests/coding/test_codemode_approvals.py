"""Codemode child approvals stay separate from the read-only subagent policy."""

from __future__ import annotations

from pathlib import Path

import anyio
import pytest

from tests.coding.test_codemode import _done, _proxied_registry, _script, _Tools
from wisp.coding.session import CodingSession
from wisp.coding.tool_execution import ConfiguredToolExecutor
from wisp.events import (
    ToolApprovalRequested,
    ToolApprovalResolved,
    ToolNestedCallEnded,
    ToolNestedCallStarted,
    ToolResultReady,
    WispEvent,
)
from wisp.mcp.discovery import MCP_CALL, McpCatalog
from wisp.providers.events import ToolCall
from wisp.providers.fake import ScriptedProvider
from wisp.rpc.host import RpcToolApprovalPolicy
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.base import Tool
from wisp.tools.context import ToolContext
from wisp.tools.files.operations import ReadTool, WriteTool
from wisp.tools.output_store import OutputStore
from wisp.tools.policy import ToolPolicy
from wisp.tools.read_output import ReadOutputTool


def test_auto_edit_child_has_independent_durable_audit(tmp_path: Path) -> None:
    tools = ToolRegistry()
    tools.register(WriteTool())
    store = JsonlSessionStore(tmp_path / "sessions")
    timeline: list[WispEvent] = []
    session = CodingSession(
        provider=ScriptedProvider(
            [_script('await write(path="child.txt", content="new")'), _done()]
        ),
        sessions=store,
        tool_registry=tools,
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.auto_edits(),
        codemode=True,
    )

    async def live(event: WispEvent) -> None:
        timeline.append(event)

    async def run() -> list[WispEvent]:
        return [event async for event in session.run("write a file", live_event_sink=live)]

    events = anyio.run(run)
    assert not any(isinstance(event, ToolApprovalRequested) for event in [*events, *timeline])
    automatic = next(event for event in timeline if isinstance(event, ToolApprovalResolved))
    assert automatic.source == "auto" and automatic.approved
    result = next(event for event in events if isinstance(event, ToolResultReady))
    assert not result.is_error and result.nested_calls[0].auto_approved
    persisted = store.latest()
    assert persisted is not None
    snapshot = next(
        message for message in persisted.read_message_page().messages if message.role == "tool"
    )
    assert snapshot.tool_result is not None and snapshot.tool_result.nested_calls is not None
    assert snapshot.tool_result.nested_calls[0].auto_approved
    assert (tmp_path / "child.txt").read_text() == "new"


class _ReadApprovalPolicy(RpcToolApprovalPolicy):
    """Exercise interactive approval for eligible read tools without side effects."""

    def requires_approval(self, tool: Tool) -> bool:
        return tool.name in {
            "lookup",
            "mcp__db__query",
            "mcp__db__read-rows",
        } or super().requires_approval(tool)


def _policy() -> _ReadApprovalPolicy:
    return _ReadApprovalPolicy(ToolApprovalPolicy.approve_tool_names({"codemode"}))


@pytest.mark.parametrize("ending", ["short", "large", "failure", "result"])
def test_caught_denial_preserves_feedback(tmp_path: Path, ending: str) -> None:
    tools = _Tools()
    policy = _policy()
    reason = "User denied this call: Ask before querying private tables."
    code = 'try:\n    await lookup(table="a")\nexcept RuntimeError as err:\n    print("skipped")'
    if ending == "result":
        code = 'await result__lookup(table="a")\nprint("skipped")'
    elif ending == "large":
        code += '\n    print("x" * 2000)\n    print(str(err))'
    elif ending == "failure":
        code += '\n    raise ValueError("x" * 2000 + str(err))'
    provider = ScriptedProvider([_script(code), _done()])
    store = OutputStore(tmp_path / "output")
    registry = tools.registry()
    registry.register(ReadOutputTool(store))
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path, max_output_bytes=320),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=policy,
        codemode=True,
    )

    async def live(event: WispEvent) -> None:
        if isinstance(event, ToolApprovalRequested):
            assert policy.resolve_approval(call_id=event.call_id, approved=False, reason=reason)

    async def run() -> None:
        async for _ in session.run("go", live_event_sink=live):
            pass
        assert not tools.lookup.calls
        (result,) = provider.calls[1].tool_results
        assert reason in result.output
        assert "1 tool call (1 failed): lookup" in result.output
        assert result.is_error == (ending == "failure")
        if ending == "failure":
            assert "Script failed" in result.output
            return
        assert "skipped" in result.output
        assert len(result.output.encode()) <= 320
        if ending == "large":
            assert "output_id=" in result.output and "read_output" in result.output
            output_id = result.output.split("output_id=")[1].split()[0]
            page = await store.read_page(
                output_id, offset=1, limit=None, max_bytes=4096, max_lines=10
            )
            assert page.lines == ("skipped", "x" * 2000, f"lookup failed: {reason}")

    try:
        anyio.run(run)
    finally:
        anyio.run(store.aclose)


@pytest.mark.parametrize("approved", [True, False], ids=["approve", "deny"])
@pytest.mark.parametrize("proxy", [False, True], ids=["direct", "proxy"])
def test_child_has_own_approval(tmp_path: Path, approved: bool, proxy: bool) -> None:
    tools = _Tools()
    if proxy:
        tools.query.name = "mcp__db__read-rows"
    policy = _policy()
    timeline: list[WispEvent] = []
    code = (
        'await mcp_call(name="mcp__db__read-rows", arguments={"table": "a"})'
        if proxy
        else 'await lookup(table="a")'
    )
    session = CodingSession(
        provider=ScriptedProvider([_script(code), _done()]),
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=policy,
        mcp_tool_exposure="on_demand" if proxy else "direct",
        codemode=True,
    )

    async def live(event: WispEvent) -> None:
        timeline.append(event)
        if isinstance(event, ToolApprovalRequested):
            assert policy.has_pending_approval(call_id=event.call_id)
            assert not tools.lookup.calls and not tools.query.calls
            assert policy.resolve_approval(call_id=event.call_id, approved=approved)

    async def run() -> list[WispEvent]:
        return [event async for event in session.run("go", live_event_sink=live)]

    events = anyio.run(run)
    started, requested, resolved, ended = timeline
    assert isinstance(started, ToolNestedCallStarted)
    assert isinstance(requested, ToolApprovalRequested)
    assert isinstance(resolved, ToolApprovalResolved)
    assert isinstance(ended, ToolNestedCallEnded)
    assert started.parent_call_id == "call-script"
    assert requested.call_id == resolved.call_id == ended.call.call_id == started.call_id
    assert requested.call_id != started.parent_call_id
    assert requested.name == (MCP_CALL if proxy else "lookup")
    assert requested.target == ("mcp__db__read-rows" if proxy else None)
    assert requested.arguments == (
        {"name": "mcp__db__read-rows", "arguments": {"table": "a"}} if proxy else {"table": "a"}
    )
    assert resolved.approved is approved
    assert ended.call.is_error is not approved
    assert (tools.query if proxy else tools.lookup).calls == ([{"table": "a"}] if approved else [])
    assert not policy.has_pending_approval(call_id=requested.call_id)
    result = next(event for event in events if isinstance(event, ToolResultReady))
    assert result.nested_calls[0].call_id == requested.call_id
    assert result.nested_calls[0].failure_code == (None if approved else "approval_denied")


@pytest.mark.parametrize("origin", ["codemode", "subagent"])
def test_missing_channel_denies(origin: str) -> None:
    tools = _Tools()
    policy = _policy()
    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
    )

    async def run() -> None:
        caller = executor.run_codemode if origin == "codemode" else executor.run_nested
        result = await caller(ToolCall(call_id="child", name="lookup", arguments={"table": "a"}))
        assert result.is_error and "approval" in result.text
        assert not policy.has_pending_approval(call_id="child")

    anyio.run(run)
    assert tools.lookup.calls == []


@pytest.mark.parametrize("proxy", [True, False])
def test_subagent_mutations_denied(proxy: bool) -> None:
    tools = _Tools()
    executor = ConfiguredToolExecutor(
        registry=_proxied_registry(tools),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_catalog=McpCatalog.from_tools([tools.query, tools.drop], connected=lambda _: True),
    )

    async def run() -> None:
        result = await executor.run_nested(
            ToolCall(
                call_id="child",
                name=MCP_CALL if proxy else tools.drop.name,
                arguments={"name": tools.drop.name, "arguments": {"table": "a"}}
                if proxy
                else {"table": "a"},
            )
        )
        assert result.is_error and "not read-only" in result.text

    anyio.run(run)
    assert tools.drop.calls == []


@pytest.mark.parametrize("approved", [True, False], ids=["approve", "deny"])
@pytest.mark.parametrize("proxy", [True, False], ids=["proxy", "direct"])
@pytest.mark.parametrize("auto", [False, True], ids=["ask", "auto"])
def test_mutations_have_own_approval(approved: bool, proxy: bool, auto: bool) -> None:
    tools = _Tools()
    policy = RpcToolApprovalPolicy(
        ToolApprovalPolicy.auto_edits() if auto else ToolApprovalPolicy.require_approval()
    )
    events: list[WispEvent] = []

    async def live(event: WispEvent) -> None:
        events.append(event)
        if isinstance(event, ToolApprovalRequested):
            assert not tools.drop.calls
            policy.resolve_approval(call_id=event.call_id, approved=approved)

    executor = ConfiguredToolExecutor(
        registry=_proxied_registry(tools),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        mcp_catalog=McpCatalog.from_tools([tools.query, tools.drop], connected=lambda _: True),
        progress_sink=live,
    )

    async def run() -> None:
        result = await executor.run_codemode(
            ToolCall(
                call_id="child",
                name=MCP_CALL if proxy else tools.drop.name,
                arguments={"name": tools.drop.name, "arguments": {"table": "a"}}
                if proxy
                else {"table": "a"},
            )
        )
        assert result.is_error is not approved

    anyio.run(run)
    requested, resolved = events
    assert isinstance(requested, ToolApprovalRequested)
    assert requested.target == (tools.drop.name if proxy else None)
    assert isinstance(resolved, ToolApprovalResolved) and resolved.approved is approved
    assert tools.drop.calls == ([{"table": "a"}] if approved else [])


@pytest.mark.parametrize("stage", ["request", "waiting", "resolved"])
def test_cancel_clears_child_approval(stage: str) -> None:
    tools = _Tools()
    policy = _policy()
    events: list[WispEvent] = []

    async def run() -> None:
        waiting = anyio.Event()
        with anyio.CancelScope() as scope:

            async def live(event: WispEvent) -> None:
                events.append(event)
                if isinstance(event, ToolApprovalRequested):
                    waiting.set()
                    if stage == "request":
                        scope.cancel()
                        await anyio.lowlevel.checkpoint()
                    if stage == "resolved":
                        policy.resolve_approval(call_id=event.call_id, approved=True)
                elif isinstance(event, ToolApprovalResolved) and event.approved:
                    scope.cancel()
                    await anyio.lowlevel.checkpoint()

            executor = ConfiguredToolExecutor(
                registry=tools.registry(),
                context=ToolContext(cwd=Path.cwd()),
                policy=ToolPolicy.allow_all_tools(),
                approval_policy=policy,
                progress_sink=live,
            )

            async def cancel_waiter() -> None:
                await waiting.wait()
                scope.cancel()

            async with anyio.create_task_group() as group:
                if stage == "waiting":
                    group.start_soon(cancel_waiter)
                await executor.run_codemode(
                    ToolCall(call_id="child", name="lookup", arguments={"table": "a"})
                )
        assert not policy.has_pending_approval(call_id="child")
        assert not policy.resolve_approval(call_id="child", approved=True)

    anyio.run(run)
    assert tools.lookup.calls == []
    assert isinstance(events[-1], ToolApprovalResolved) and not events[-1].approved


@pytest.mark.parametrize("stage", ["request", "resolved"])
def test_failed_delivery_never_runs(stage: str) -> None:
    tools = _Tools()
    policy = _policy()

    async def live(event: WispEvent) -> None:
        if isinstance(event, ToolApprovalRequested):
            if stage == "request":
                raise OSError("channel closed")
            policy.resolve_approval(call_id=event.call_id, approved=True)
        elif isinstance(event, ToolApprovalResolved) and event.approved:
            raise OSError("channel closed")

    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )

    async def run() -> None:
        result = await executor.run_codemode(
            ToolCall(call_id="child", name="lookup", arguments={"table": "a"})
        )
        assert result.is_error and "was not run" in result.text
        assert not policy.has_pending_approval(call_id="child")

    anyio.run(run)
    assert not tools.lookup.calls


def test_approvals_do_not_overlap() -> None:
    tools = _Tools()
    policy = _policy()
    events: list[WispEvent] = []

    async def live(event: WispEvent) -> None:
        events.append(event)
        if isinstance(event, ToolApprovalRequested):
            # Let the other child reach the approval lock before releasing this one.
            await anyio.lowlevel.checkpoint()
            policy.resolve_approval(call_id=event.call_id, approved=True)

    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )

    async def one(call_id: str) -> None:
        result = await executor.run_codemode(
            ToolCall(call_id=call_id, name="lookup", arguments={"table": call_id})
        )
        assert not result.is_error

    async def run() -> None:
        async with anyio.create_task_group() as group:
            group.start_soon(one, "one")
            group.start_soon(one, "two")

    anyio.run(run)
    assert [event.type for event in events] == [
        "tool.approval.requested",
        "tool.approval.resolved",
    ] * 2
    assert len(tools.lookup.calls) == 2


def test_preapproved_child_needs_no_channel() -> None:
    tools = _Tools()
    policy = _policy()
    policy.approved_tools = frozenset({"lookup"})
    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
    )

    async def run() -> None:
        result = await executor.run_codemode(
            ToolCall(call_id="child", name="lookup", arguments={"table": "a"})
        )
        assert not result.is_error

    anyio.run(run)
    assert tools.lookup.calls == [{"table": "a"}]


@pytest.mark.parametrize("path", ["allowed.txt", "secret.txt"])
def test_protected_reads_stay_blocked(tmp_path: Path, path: str) -> None:
    (tmp_path / path).write_text("fixture-content")
    registry = ToolRegistry()
    registry.register(ReadTool())
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path, protected_paths=("secret.txt",)),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
    )

    async def run() -> None:
        result = await executor.run_codemode(
            ToolCall(call_id="child", name="read", arguments={"path": path})
        )
        if path == "secret.txt":
            assert result.is_error and "protected" in result.text
            assert "fixture-content" not in result.text
        else:
            assert not result.is_error and "fixture-content" in result.text

    anyio.run(run)


def test_policy_denial_precedes_approval() -> None:
    tools = _Tools()
    policy = _policy()
    events: list[WispEvent] = []

    async def live(event: WispEvent) -> None:
        events.append(event)

    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_tool_names({"mcp__db__query"}),
        approval_policy=policy,
        progress_sink=live,
    )

    async def run() -> None:
        result = await executor.run_codemode(
            ToolCall(call_id="child", name="lookup", arguments={"table": "a"})
        )
        assert result.is_error
        assert not policy.has_pending_approval(call_id="child")

    anyio.run(run)
    assert not events and not tools.lookup.calls


def test_confirmations_remain_per_call() -> None:
    tools = _Tools()
    tools.lookup.confirm_every_call = True
    policy = RpcToolApprovalPolicy(ToolApprovalPolicy.approve_all())
    policy.register_confirmation("lookup", lambda _name, _arguments: None)
    events: list[WispEvent] = []

    async def live(event: WispEvent) -> None:
        events.append(event)
        if isinstance(event, ToolApprovalRequested):
            assert not event.grants_allowed
            policy.resolve_approval(call_id=event.call_id, approved=True, scope="all_session")

    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )

    async def run() -> None:
        for call_id in ("one", "two"):
            result = await executor.run_codemode(
                ToolCall(call_id=call_id, name="lookup", arguments={"table": "a"})
            )
            assert not result.is_error

    anyio.run(run)
    assert sum(isinstance(event, ToolApprovalRequested) for event in events) == 2
    assert len(tools.lookup.calls) == 2


def test_queued_child_reuses_command_prefix_rule(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A command prefix grant from child 1 auto-approves queued child 2 without prompting."""
    from dataclasses import dataclass, field

    from wisp.tools.base import ToolArguments, ToolInputSchema
    from wisp.tools.codemode.tool import CodemodeTool
    from wisp.tools.result import ToolResult

    @dataclass
    class _FakeBash:
        name: str = "bash"
        safety: str = "command"
        description: str = "Run a shell command."
        input_schema: ToolInputSchema = field(
            default_factory=lambda: {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            }
        )
        calls: list[str] = field(default_factory=list)

        async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
            command = str(arguments["command"])
            self.calls.append(command)
            return ToolResult(text=f"ok: {command}")

    project = tmp_path / "project"
    project.mkdir()
    monkeypatch.setattr("wisp.rpc.host.save_command_allow_rule", lambda _proj, prefix: (prefix,))
    bash = _FakeBash()
    policy = RpcToolApprovalPolicy(
        ToolApprovalPolicy.approve_tool_names({"codemode"}), project_path=project
    )
    timeline: list[WispEvent] = []
    registry = ToolRegistry()
    registry.register(bash)
    executors: list[ConfiguredToolExecutor] = []
    counter = 0
    both_entered = anyio.Event()

    async def call_child(name: str, arguments: dict[str, object]) -> object:
        nonlocal counter
        counter += 1
        call_id = f"child-{counter}"
        if counter == 2:
            both_entered.set()
        return await executors[0].run_codemode(
            ToolCall(call_id=call_id, name=name, arguments=arguments)
        )

    registry.register(CodemodeTool([bash], call_child))

    async def live(event: WispEvent) -> None:
        timeline.append(event)
        if isinstance(event, ToolApprovalRequested):
            # Ensure the sibling has entered Python and is queued on the lock before resolving.
            with anyio.fail_after(5):
                await both_entered.wait()
            await anyio.wait_all_tasks_blocked()
            assert policy.resolve_approval(
                call_id=event.call_id, approved=True, scope="command_prefix_project"
            )

    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=project),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )
    executors.append(executor)

    async def run() -> object:
        events = [
            event
            async for event in executor.execute(
                ToolCall(
                    call_id="script-1",
                    name="codemode",
                    arguments={
                        "code": (
                            "import asyncio\n"
                            "await asyncio.gather("
                            'bash(command="cargo test --lib"), '
                            'bash(command="cargo test --doc"))'
                        )
                    },
                )
            )
        ]
        return events[-1]

    ended = anyio.run(run)
    requested = [event for event in timeline if isinstance(event, ToolApprovalRequested)]
    resolved = [event for event in timeline if isinstance(event, ToolApprovalResolved)]
    assert len(requested) == 1
    assert len(resolved) == 2
    assert resolved[0].source is None and resolved[0].approved
    assert resolved[1].source == "auto"
    assert resolved[1].rule_id == "command_allow_rule_v1"
    assert resolved[1].approved
    assert sorted(bash.calls) == ["cargo test --doc", "cargo test --lib"]
    assert not ended.is_error
    auto_nested = [call for call in ended.nested_calls if call.auto_approved]
    assert len(auto_nested) == 1
    assert auto_nested[0].call_id == resolved[1].call_id
    assert auto_nested[0].approval_note and "cargo test" in auto_nested[0].approval_note


def test_queued_child_reuses_workspace_edit_atomic_writes(tmp_path: Path) -> None:
    """A workspace_edit_v1 decision inside the lock propagates atomic_writes_only."""
    from dataclasses import dataclass, field

    from wisp.tools.base import ToolArguments, ToolInputSchema
    from wisp.tools.result import ToolResult

    @dataclass
    class _SpyWrite:
        name: str = "write"
        safety: str = "mutating"
        description: str = "Write a file."
        input_schema: ToolInputSchema = field(
            default_factory=lambda: {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            }
        )
        atomic_flags: dict[str, bool] = field(default_factory=dict)

        async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
            self.atomic_flags[str(arguments["path"])] = context.atomic_writes_only
            return ToolResult(text="wrote")

    class _ModeFlipPolicy(RpcToolApprovalPolicy):
        async def evaluate_call(self, tool: Tool, *, arguments: object, context: ToolContext):
            from wisp.tools.approval import ToolApprovalDecision

            if self.mode == "auto" and tool.name == "write":
                return ToolApprovalDecision(
                    approved=True,
                    reason="Auto-approved: workspace edit",
                    rule_id="workspace_edit_v1",
                )
            return None

    tool = _SpyWrite()
    policy = _ModeFlipPolicy(ToolApprovalPolicy.require_approval())
    timeline: list[WispEvent] = []
    registry = ToolRegistry()
    registry.register(tool)

    async def live(event: WispEvent) -> None:
        timeline.append(event)
        if isinstance(event, ToolApprovalRequested):
            await anyio.wait_all_tasks_blocked()
            policy.mode = "auto"
            assert policy.resolve_approval(call_id=event.call_id, approved=True, scope="once")

    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )

    async def run() -> None:
        async with anyio.create_task_group() as group:
            group.start_soon(
                executor.run_codemode,
                ToolCall(call_id="c1", name="write", arguments={"path": "a.txt", "content": "1"}),
            )
            group.start_soon(
                executor.run_codemode,
                ToolCall(call_id="c2", name="write", arguments={"path": "b.txt", "content": "2"}),
            )

    anyio.run(run)
    requested = [event for event in timeline if isinstance(event, ToolApprovalRequested)]
    resolved = [event for event in timeline if isinstance(event, ToolApprovalResolved)]
    assert len(requested) == 1
    assert len(resolved) == 2
    assert resolved[1].source == "auto" and resolved[1].rule_id == "workspace_edit_v1"
    assert tool.atomic_flags == {"a.txt": False, "b.txt": True}


def test_queued_child_keeps_confirm_every_call() -> None:
    """Re-evaluation inside the approval lock never bypasses confirm_every_call."""
    from wisp.tools.approval import ToolApprovalDecision

    class _AlwaysAllowAfterFirst(RpcToolApprovalPolicy):
        granted: bool = False

        async def evaluate_call(self, tool: Tool, *, arguments: object, context: ToolContext):
            if self.granted:
                return ToolApprovalDecision(
                    approved=True, reason="rule", rule_id="command_allow_rule_v1"
                )
            return None

    tools = _Tools()
    tools.lookup.confirm_every_call = True
    policy = _AlwaysAllowAfterFirst(ToolApprovalPolicy.approve_all())
    policy.register_confirmation("lookup", lambda _name, _arguments: None)
    requested: list[ToolApprovalRequested] = []

    async def live(event: WispEvent) -> None:
        if isinstance(event, ToolApprovalRequested):
            requested.append(event)
            await anyio.wait_all_tasks_blocked()
            policy.granted = True
            policy.resolve_approval(call_id=event.call_id, approved=True, scope="once")

    executor = ConfiguredToolExecutor(
        registry=tools.registry(),
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )

    async def run() -> None:
        async with anyio.create_task_group() as group:
            group.start_soon(
                executor.run_codemode,
                ToolCall(call_id="c1", name="lookup", arguments={"table": "a"}),
            )
            group.start_soon(
                executor.run_codemode,
                ToolCall(call_id="c2", name="lookup", arguments={"table": "b"}),
            )

    anyio.run(run)
    assert len(requested) == 2
    assert len(tools.lookup.calls) == 2


def _make_timed_script_executor(
    tools: _Tools,
    *,
    policy: RpcToolApprovalPolicy,
    wall_seconds: float,
    live,
) -> ConfiguredToolExecutor:
    from wisp.tools.codemode.sandbox import ScriptLimits
    from wisp.tools.codemode.tool import CodemodeTool

    registry = tools.registry()
    executors: list[ConfiguredToolExecutor] = []
    counter = 0

    async def call_child(name: str, arguments: dict[str, object]) -> object:
        nonlocal counter
        counter += 1
        return await executors[0].run_codemode(
            ToolCall(call_id=f"child-{counter}", name=name, arguments=arguments)
        )

    registry.register(
        CodemodeTool(
            [tools.query, tools.lookup], call_child, limits=ScriptLimits(wall_seconds=wall_seconds)
        )
    )
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=Path.cwd()),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=policy,
        progress_sink=live,
    )
    executors.append(executor)
    return executor


def test_approval_wait_paused_from_wall_timeout() -> None:
    """Waiting for human approval past wall_seconds does not time out the script."""
    pytest.importorskip("pydantic_monty")
    tools = _Tools()
    policy = _policy()

    async def run() -> object:
        requested = anyio.Event()
        call_id = ""

        async def live(event: WispEvent) -> None:
            nonlocal call_id
            if isinstance(event, ToolApprovalRequested):
                call_id = event.call_id
                requested.set()

        executor = _make_timed_script_executor(tools, policy=policy, wall_seconds=0.6, live=live)

        async def approve_later() -> None:
            await requested.wait()
            await anyio.sleep(0.9)
            assert policy.resolve_approval(call_id=call_id, approved=True)

        with anyio.fail_after(10):
            async with anyio.create_task_group() as group:
                group.start_soon(approve_later)
                try:
                    events = [
                        event
                        async for event in executor.execute(
                            ToolCall(
                                call_id="script-pause",
                                name="codemode",
                                arguments={"code": 'await lookup(table="a")'},
                            )
                        )
                    ]
                finally:
                    group.cancel_scope.cancel()
        return events[-1]

    ended = anyio.run(run)
    assert not ended.is_error
    assert tools.lookup.calls == [{"table": "a"}]


def test_non_approval_time_still_bounded() -> None:
    """Pre-approval and post-approval execution share the wall_seconds budget."""
    pytest.importorskip("pydantic_monty")
    from tests.coding.test_codemode import _Tool

    tools = _Tools(query=_Tool("query", delay=0.35), lookup=_Tool("lookup", delay=0.45))
    policy = _policy()

    async def run() -> object:
        requested = anyio.Event()
        call_id = ""

        async def live(event: WispEvent) -> None:
            nonlocal call_id
            if isinstance(event, ToolApprovalRequested):
                call_id = event.call_id
                requested.set()

        executor = _make_timed_script_executor(tools, policy=policy, wall_seconds=0.6, live=live)

        async def approve_later() -> None:
            await requested.wait()
            await anyio.sleep(0.9)
            assert policy.resolve_approval(call_id=call_id, approved=True)

        with anyio.fail_after(10):
            async with anyio.create_task_group() as group:
                group.start_soon(approve_later)
                try:
                    events = [
                        event
                        async for event in executor.execute(
                            ToolCall(
                                call_id="script-budget",
                                name="codemode",
                                arguments={
                                    "code": 'await query(table="q")\nawait lookup(table="a")'
                                },
                            )
                        )
                    ]
                finally:
                    group.cancel_scope.cancel()
        return events[-1]

    ended = anyio.run(run)
    assert ended.is_error and "timeout" in ended.output


def test_outer_cancel_during_paused_approval() -> None:
    """Cancelling the caller interrupts a paused approval and clears the prompt."""
    pytest.importorskip("pydantic_monty")
    tools = _Tools()
    policy = _policy()
    timeline: list[WispEvent] = []

    async def run() -> None:
        requested = anyio.Event()
        call_id = ""

        async def live(event: WispEvent) -> None:
            nonlocal call_id
            timeline.append(event)
            if isinstance(event, ToolApprovalRequested):
                call_id = event.call_id
                requested.set()

        executor = _make_timed_script_executor(tools, policy=policy, wall_seconds=0.6, live=live)

        with anyio.fail_after(10):
            with anyio.CancelScope() as outer:

                async def cancel_later() -> None:
                    await requested.wait()
                    # Wait past wall_seconds to confirm the approval pause is active.
                    await anyio.sleep(0.9)
                    assert policy.has_pending_approval(call_id=call_id)
                    outer.cancel()

                async with anyio.create_task_group() as group:
                    group.start_soon(cancel_later)
                    try:
                        async for _ in executor.execute(
                            ToolCall(
                                call_id="script-cancel",
                                name="codemode",
                                arguments={"code": 'await lookup(table="a")'},
                            )
                        ):
                            pass
                    finally:
                        group.cancel_scope.cancel()

        assert outer.cancel_called
        assert not policy.has_pending_approval(call_id=call_id)
        assert not policy.resolve_approval(call_id=call_id, approved=True)

    anyio.run(run)
    assert not tools.lookup.calls
    resolved = [event for event in timeline if isinstance(event, ToolApprovalResolved)]
    assert len(resolved) == 1 and not resolved[0].approved


def test_script_failure_clears_approval(tmp_path: Path) -> None:
    """A sibling failure clears the pending approval while the model run continues."""

    from wisp.events import ToolExecutionEnded
    from wisp.tools.result import ToolError, ToolResult

    tools = _Tools()
    policy = _policy()
    timeline: list[WispEvent] = []

    async def run() -> list[WispEvent]:
        requested = anyio.Event()
        cleanup_entered = anyio.Event()
        cleanup_released = anyio.Event()

        class FailingRead:
            name = "fail"
            safety = "read"
            description = "Fail after the other child requests approval."
            input_schema = {"type": "object", "properties": {}}

            async def run(self, arguments: object, context: ToolContext) -> ToolResult:
                await requested.wait()
                raise ToolError("sibling failed")

        registry = tools.registry()
        registry.register(FailingRead())
        session = CodingSession(
            provider=ScriptedProvider(
                [
                    _script('import asyncio\nawait asyncio.gather(lookup(table="a"), fail())'),
                    _done(),
                ]
            ),
            sessions=JsonlSessionStore(tmp_path / "sessions"),
            tool_registry=registry,
            tool_context=ToolContext(cwd=tmp_path),
            tool_policy=ToolPolicy.allow_all_tools(),
            tool_approval_policy=policy,
            codemode=True,
        )

        async def live(event: WispEvent) -> None:
            if isinstance(event, ToolApprovalResolved):
                cleanup_entered.set()
                await cleanup_released.wait()
            timeline.append(event)
            if isinstance(event, ToolApprovalRequested):
                requested.set()

        async def release_cleanup() -> None:
            await cleanup_entered.wait()
            await anyio.wait_all_tasks_blocked()
            try:
                assert not any(isinstance(event, ToolExecutionEnded) for event in timeline)
            finally:
                cleanup_released.set()

        events = []
        with anyio.fail_after(10):
            async with anyio.create_task_group() as group:
                group.start_soon(release_cleanup)
                async for event in session.run("go", live_event_sink=live):
                    timeline.append(event)
                    events.append(event)
        return events

    events = anyio.run(run)
    approval = next(event for event in timeline if isinstance(event, ToolApprovalRequested))
    resolved = next(event for event in timeline if isinstance(event, ToolApprovalResolved))
    ended = next(event for event in timeline if isinstance(event, ToolExecutionEnded))
    assert not resolved.approved and resolved.call_id == approval.call_id
    assert timeline.index(resolved) < timeline.index(ended)
    assert not policy.has_pending_approval(call_id=approval.call_id)
    assert not policy.resolve_approval(call_id=approval.call_id, approved=True)
    assert not tools.lookup.calls
    assert next(event for event in events if isinstance(event, ToolResultReady)).is_error
    assert events[-1].type == "agent.completed"
