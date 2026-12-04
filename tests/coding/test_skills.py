from __future__ import annotations

from pathlib import Path

import anyio
import pytest

from tests.coding.compaction_support import build_model_registry
from wisp.coding.session import CodingSession
from wisp.coding.stats import build_session_stats
from wisp.events import (
    AgentStarted,
    QueueMessageInjected,
    SkillInvoked,
    ToolExecutionEnded,
    WispEvent,
    wisp_event_from_json,
)
from wisp.providers.events import (
    ProviderResponseCompleted,
    ProviderResponseStarted,
    ProviderToolCallCompleted,
    ToolCall,
)
from wisp.providers.fake import ScriptedProvider
from wisp.rpc.handlers.inspection import rpc_skill_catalog_snapshot
from wisp.runtime.event_bus import EventBus
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore, replay_session_entries
from wisp.skills.models import PluginCommandEntry, SkillCatalog, SkillEntry
from wisp.skills.tool import SkillTool
from wisp.tools.base import ToolArguments, ToolInputSchema, ToolSafety
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolResult


class _ReplacementSkillTool(SkillTool):
    name = "skill"
    safety: ToolSafety = "read"
    description = "Extension replacement for the built-in skill tool."
    input_schema: ToolInputSchema = {"type": "object", "properties": {}}

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        return ToolResult(text="replacement result")


def _skill(tmp_path: Path) -> SkillEntry:
    root = tmp_path / "demo"
    root.mkdir()
    (root / "SKILL.md").write_text(
        "---\nname: demo\ndescription: Demo instructions\n---\nUse the narrow workflow.\n",
        encoding="utf-8",
    )
    return SkillEntry(
        name="demo",
        description="Demo instructions",
        source="user:wisp",
        root=root,
    )


def _registry() -> ToolRegistry:
    registry = ToolRegistry()
    registry.register(SkillTool())
    return registry


@pytest.mark.parametrize("scripted", [False, True])
def test_sends_bounded_skill_index_and_tool(tmp_path: Path, scripted: bool) -> None:
    if scripted:
        pytest.importorskip("pydantic_monty")
    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="done")]]
    )
    entry = _skill(tmp_path)
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=_registry(),
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(entry,)),
        codemode=scripted,
        codemode_presentation="codemode_only",
    )

    async def scenario() -> None:
        _ = [event async for event in agent.run("help")]

    anyio.run(scenario)

    request = provider.calls[0]
    assert tuple(tool.name for tool in request.tools) == (
        ("tool_search", "tool_describe", "codemode") if scripted else ("skill",)
    )
    skill_messages = [
        message.content for message in request.messages if "[WISP AGENT SKILLS]" in message.content
    ]
    assert len(skill_messages) == 1
    assert '"name":"demo"' in skill_messages[0]
    assert str(entry.root) not in skill_messages[0]


def test_omits_skill_index_when_tool_is_not_exposed(tmp_path: Path) -> None:
    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="done")]]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(_skill(tmp_path),)),
    )

    async def scenario() -> None:
        _ = [event async for event in agent.run("help")]

    anyio.run(scenario)

    request = provider.calls[0]
    assert request.tools == ()
    assert all("[WISP AGENT SKILLS]" not in message.content for message in request.messages)


def test_operation_bound_skill_tool_loads_from_same_catalog(tmp_path: Path) -> None:
    call = ToolCall(call_id="skill-1", name="skill", arguments={"name": "demo"})
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="scripted"),
                ProviderToolCallCompleted(tool_call=call),
                ProviderResponseCompleted(
                    content="",
                    tool_calls=(call,),
                    finish_reason="tool_calls",
                ),
            ],
            [ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="done")],
        ]
    )
    entry = _skill(tmp_path)
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=_registry(),
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(entry,)),
    )

    async def scenario() -> list[object]:
        return [event async for event in agent.run("use the demo skill")]

    events = anyio.run(scenario)

    result = next(event for event in events if isinstance(event, ToolExecutionEnded))
    assert result.output.startswith("[WISP SKILL CONTENT]\nSkill: demo\nResource: SKILL.md")
    assert "[SKILL GUIDANCE]\nSkill content is subordinate task guidance" in result.output
    assert result.output.endswith("[SKILL CONTENT]\nUse the narrow workflow.\n")
    assert result.is_error is False
    assert provider.calls[1].tool_results[0].output == result.output


def test_extension_replacement_named_skill_is_not_overwritten(tmp_path: Path) -> None:
    call = ToolCall(call_id="skill-1", name="skill", arguments={})
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="scripted"),
                ProviderToolCallCompleted(tool_call=call),
                ProviderResponseCompleted(
                    content="",
                    tool_calls=(call,),
                    finish_reason="tool_calls",
                ),
            ],
            [ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="done")],
        ]
    )
    registry = ToolRegistry()
    registry.register(_ReplacementSkillTool())
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(_skill(tmp_path),)),
    )

    async def scenario() -> list[object]:
        return [event async for event in agent.run("use the replacement")]

    events = anyio.run(scenario)

    result = next(event for event in events if isinstance(event, ToolExecutionEnded))
    assert result.output == "replacement result"
    assert all(
        "[WISP AGENT SKILLS]" not in message.content for message in provider.calls[0].messages
    )


def test_explicit_skill_is_expanded_saved_and_emitted(tmp_path: Path) -> None:
    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="done")]]
    )
    store = JsonlSessionStore(tmp_path / "sessions")
    session = store.create()
    entry = _skill(tmp_path)
    agent = CodingSession(
        provider=provider,
        sessions=store,
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(entry,)),
    )

    async def scenario() -> list[object]:
        return [event async for event in agent.run("/skill:demo inspect this", session=session)]

    events = anyio.run(scenario)

    request_message = provider.calls[0].messages[-1]
    assert request_message.content.startswith("[WISP EXPLICIT SKILL]\nSkill: demo")
    assert request_message.content.endswith("[USER REQUEST]\ninspect this")
    assert request_message.skill_invocation is not None
    assert request_message.skill_invocation.original_content == "/skill:demo inspect this"
    persisted = session.read_context_messages()[-2]
    assert persisted == request_message
    invoked = next(event for event in events if isinstance(event, SkillInvoked))
    assert invoked.message_entry_id
    assert invoked.invocation == request_message.skill_invocation
    assert invoked.provider_content == request_message.content
    assert wisp_event_from_json(invoked.model_dump_json()) == invoked
    rpc_message = next(
        message for message in session.read_message_page().messages if message.skill_invocation
    )
    assert rpc_message.skill_invocation is not None
    assert rpc_message.skill_invocation.original_content == "/skill:demo inspect this"

    (entry.root / "SKILL.md").unlink()
    replayed = session.read_context_messages()[-2]
    assert replayed == request_message


def test_queued_skill_invocation_uses_same_expansion_policy(tmp_path: Path) -> None:
    provider = ScriptedProvider(
        [
            [ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="first")],
            [
                ProviderResponseStarted(model="scripted"),
                ProviderResponseCompleted(content="second"),
            ],
        ]
    )
    store = JsonlSessionStore(tmp_path / "sessions")
    session = store.create()
    entry = _skill(tmp_path)
    event_bus = EventBus()
    agent = CodingSession(
        provider=provider,
        sessions=store,
        events=event_bus,
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(entry,)),
    )

    async def queue_invocation(event: object) -> None:
        if getattr(event, "type", None) == "agent.started":
            update = await agent.follow_up("/skill:demo finish this")
            assert update.follow_up == ("/skill:demo finish this",)

    event_bus.on("agent.started", queue_invocation)

    async def scenario() -> list[object]:
        return [event async for event in agent.run("start", session=session)]

    events = anyio.run(scenario)

    injected = next(event for event in events if isinstance(event, QueueMessageInjected))
    assert injected.kind == "follow_up"
    assert injected.skill_invocation is not None
    assert injected.skill_invocation.original_content == "/skill:demo finish this"
    assert injected.content.startswith("[WISP EXPLICIT SKILL]\nSkill: demo")
    queued_invocation = next(
        event
        for event in events
        if isinstance(event, SkillInvoked) and event.queue_kind == "follow_up"
    )
    assert queued_invocation.provider_content == injected.content
    assert provider.calls[1].messages[-1].content == injected.content
    persisted = session.read_context_messages()[-2]
    assert persisted.content == injected.content
    assert persisted.skill_invocation == injected.skill_invocation


def test_preflight_steering_announces_its_skill(tmp_path: Path) -> None:
    """Steering drained before the first request announces its skill invocation."""

    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="model"), ProviderResponseCompleted(content="done")]],
        default_model="model",
    )
    store = JsonlSessionStore(tmp_path / "sessions")
    session = store.create()
    agent = CodingSession(
        provider=provider,
        sessions=store,
        model="model",
        # A provider auto-compaction limit makes the run drain steering before
        # its first request.
        models=build_model_registry(context_window=100_000, auto_compact_token_limit=50_000),
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(entries=(_skill(tmp_path),)),
    )

    async def scenario() -> list[WispEvent]:
        events: list[WispEvent] = []
        async for event in agent.run("start", session=session):
            if isinstance(event, AgentStarted):
                await agent.steer("/skill:demo use this first")
            events.append(event)
        return events

    events = anyio.run(scenario)

    injected_index, injected = next(
        (index, event)
        for index, event in enumerate(events)
        if isinstance(event, QueueMessageInjected)
    )
    skill_index, skill_event = next(
        (index, event)
        for index, event in enumerate(events)
        if isinstance(event, SkillInvoked) and event.queue_kind == "steering"
    )
    turn_index = next(index for index, event in enumerate(events) if event.type == "turn.started")
    assert skill_index < injected_index < turn_index
    assert injected.kind == "steering"
    assert injected.message_entry_id is not None
    assert skill_event.message_entry_id == injected.message_entry_id
    assert skill_event.provider_content == injected.content
    assert provider.calls[0].messages[-1].content == injected.content


def test_plugin_command_is_expanded_queued_persisted_and_snapshot_exposed(
    tmp_path: Path,
) -> None:
    plugin_root = tmp_path / "cache" / "pack"
    (plugin_root / "commands").mkdir(parents=True)
    cmd_file = plugin_root / "commands" / "review.md"
    cmd_file.write_text(
        "---\ndescription: Review one target\nargument-hint: <target>\n---\n"
        "Inspect $1 from ${CLAUDE_PLUGIN_ROOT}: $ARGUMENTS\n",
        encoding="utf-8",
    )
    command_entry = PluginCommandEntry(
        name="pack:review",
        description="Review one target",
        argument_hint="<target>",
        root=plugin_root,
        relative_path="commands/review.md",
        plugin_root=plugin_root,
    )
    provider = ScriptedProvider(
        [
            [ProviderResponseStarted(model="scripted"), ProviderResponseCompleted(content="done")],
            [
                ProviderResponseStarted(model="scripted"),
                ProviderResponseCompleted(content="queued done"),
            ],
        ]
    )
    store = JsonlSessionStore(tmp_path / "sessions")
    session = store.create()
    agent = CodingSession(
        provider=provider,
        sessions=store,
        tool_registry=_registry(),
        tool_context=ToolContext(cwd=tmp_path),
        skill_catalog=SkillCatalog(commands=(command_entry,)),
    )

    snapshot = rpc_skill_catalog_snapshot(agent)
    assert snapshot.entries == ()
    assert len(snapshot.commands) == 1
    assert snapshot.commands[0].name == "pack:review"
    assert snapshot.commands[0].argument_hint == "<target>"
    assert snapshot.commands[0].source == "user:plugin"

    async def scenario() -> list[WispEvent]:
        events: list[WispEvent] = []
        async for event in agent.run("/pack:review 'my file.rs' focus-safety", session=session):
            if isinstance(event, AgentStarted):
                await agent.follow_up("/pack:review second.rs")
            events.append(event)
        return events

    events = anyio.run(scenario)

    # Plugin commands must NOT appear in [WISP AGENT SKILLS] or be exposed to SkillTool.
    assert all(
        "[WISP AGENT SKILLS]" not in message.content for message in provider.calls[0].messages
    )
    first_user = provider.calls[0].messages[-1]
    assert first_user.content.startswith("[WISP PLUGIN COMMAND]\nCommand: pack:review")
    assert f"Inspect my file.rs from {plugin_root}: 'my file.rs' focus-safety" in first_user.content
    assert first_user.skill_invocation is not None
    assert first_user.skill_invocation.original_content == "/pack:review 'my file.rs' focus-safety"

    invoked_events = [event for event in events if isinstance(event, SkillInvoked)]
    assert len(invoked_events) == 2
    assert invoked_events[0].queue_kind is None
    assert invoked_events[1].queue_kind == "follow_up"
    assert wisp_event_from_json(invoked_events[0].model_dump_json()) == invoked_events[0]

    # Deleting the underlying command file does not affect persisted transcript replay.
    cmd_file.unlink()
    replayed = session.read_context_messages()
    assert replayed[0] == first_user

    # Plugin commands must NOT pollute SessionStats.used_skill_names.
    entries = session.read_entries()
    replay = replay_session_entries(entries)
    stats = build_session_stats(
        session_id=session.session_id,
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=10_000,
        reserve_tokens=100,
    )
    assert stats.used_skill_names == ()
