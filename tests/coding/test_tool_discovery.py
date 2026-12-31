"""Unified discovery describes the current run without granting execution permission."""

import json
from pathlib import Path

import anyio
import pytest

from tests.agent.loop.support import tool_call_stream
from tests.coding.test_codemode import _done, _McpTool, _script, _Tool, _Tools
from wisp.coding.session import CodingSession
from wisp.events import CodemodePresentation, ToolResultReady, WispEvent
from wisp.mcp.config import McpToolExposure
from wisp.providers.base import ToolSpec
from wisp.providers.events import ProviderEvent, ToolCall
from wisp.providers.fake import ScriptedProvider
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.base import ToolPromptMetadata
from wisp.tools.context import ToolContext
from wisp.tools.policy import ToolPolicy


def _call(tool_name: str, **arguments: object) -> list[ProviderEvent]:
    return tool_call_stream(
        ToolCall(call_id=f"call-{tool_name}", name=tool_name, arguments=arguments)
    )


def _results(events: list[WispEvent]) -> list[ToolResultReady]:
    return [event for event in events if isinstance(event, ToolResultReady)]


@pytest.mark.parametrize("exposure", ["direct", "on_demand"])
def test_catalog_includes_both_sources(tmp_path: Path, exposure: McpToolExposure) -> None:
    tools = _Tools()
    registry = tools.registry()
    registry.register(tools.lookup, prompt=ToolPromptMetadata(guidelines=("Use current tables.",)))
    provider = ScriptedProvider(
        [
            _call("tool_search", query=""),
            _call("tool_describe", name="lookup"),
            _script("await mcp__db__query(table='current')"),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        mcp_tool_exposure=exposure,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("discover and query")]

    search, description, called = _results(anyio.run(run))
    assert not any(result.is_error for result in (search, description, called))
    entries = {entry["name"]: entry for entry in json.loads(search.output)["tools"]}
    assert entries["lookup"]["namespace"] == "builtin"
    assert entries["mcp__db__query"]["namespace"] == "mcp:db"
    assert entries["mcp__db__drop"]["requires_confirmation"] is True
    assert tools.drop.calls == []
    detail = json.loads(description.output)
    assert detail["guidelines"] == ["Use current tables."]
    assert detail["input_schema"]["required"] == ["table"]
    assert tools.query.calls == [{"table": "current"}]
    offered = {tool.name for tool in provider.calls[0].tools}
    assert {"codemode", "tool_search", "tool_describe"} <= offered
    assert "tool_search" not in registry.names()  # Per-run readers do not leak into startup state.


@pytest.mark.parametrize("restricted", ["policy", "operation"])
def test_catalog_respects_run_scope(tmp_path: Path, restricted: str) -> None:
    tools = _Tools()
    registry = tools.registry()
    provider = ScriptedProvider([_call("tool_search", query=""), _done()])
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tools=registry.specs(),  # Explicit specs must not bypass the session policy.
        tool_context=ToolContext(cwd=tmp_path),
        tool_policy=(
            ToolPolicy.allow_tool_names({"lookup"})
            if restricted == "policy"
            else ToolPolicy.allow_all_tools()
        ),
        codemode=True,
        mcp_tool_exposure="on_demand",
    )

    async def run() -> list[WispEvent]:
        return [
            event
            async for event in agent.run(
                "discover",
                operation_tool_names=frozenset({"lookup"}) if restricted == "operation" else None,
            )
        ]

    (result,) = _results(anyio.run(run))
    assert not result.is_error
    assert [entry["name"] for entry in json.loads(result.output)["tools"]] == ["lookup"]
    assert tools.query.calls == []
    if restricted == "policy":
        assert agent.scriptable_mcp_tools() == (0, 0)


def test_discovery_does_not_approve(tmp_path: Path) -> None:
    tools = _Tools()
    tools.lookup.confirm_every_call = True
    provider = ScriptedProvider(
        [_call("tool_describe", name="lookup"), _script("await lookup(table='private')"), _done()]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        tool_approval_policy=ToolApprovalPolicy.approve_all(),
        codemode=True,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("describe then call")]

    description, denied = _results(anyio.run(run))
    assert not description.is_error
    assert json.loads(description.output)["requires_confirmation"] is True
    assert denied.is_error
    assert tools.lookup.calls == []


def test_existing_name_is_preserved(tmp_path: Path) -> None:
    tools = _Tools()
    tools.lookup.name = "tool_search"
    provider = ScriptedProvider([_done()])
    registry = tools.registry()
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        codemode=True,
    )

    async def run() -> None:
        async for _ in agent.run("hello"):
            pass

    anyio.run(run)
    offered = {tool.name: tool for tool in provider.calls[0].tools}
    assert offered["tool_search"] == ToolSpec.from_tool(tools.lookup)
    assert "tool_describe" not in offered


@pytest.mark.parametrize("presentation", ["direct_and_codemode", "codemode_only"])
def test_compact_instructions_offer_advanced_help(
    tmp_path: Path, presentation: CodemodePresentation
) -> None:
    tools = _Tools()
    provider = ScriptedProvider(
        [
            _call("tool_describe", name="codemode"),
            _script("guide = await tool_describe(name='codemode')\nprint(guide['guide'])"),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        codemode_presentation=presentation,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("check script help")]

    direct, script = _results(anyio.run(run))
    brief = next(t.description for t in provider.calls[0].tools if t.name == "codemode")
    assert len(brief.encode()) < 2400
    for spec in provider.calls[0].tools:
        if spec.name in {"codemode", "tool_search", "tool_describe"}:
            assert "mcp_call" not in spec.description
    for term in (
        "tool_describe(name='codemode')",
        "approval",
        "try_store",
        "64 KiB",
        "small IDs",
        "same page",
        "await load(key)",
        "exit_code",
        "not rolled back",
        "await ",
        "required_args",
        "matches[0] if matches else None",
        "next(generator)",
    ):
        assert term in brief
    assert "annotate heterogeneous" not in brief
    assert not direct.is_error and not script.is_error
    guide = json.loads(direct.output)["guide"]
    assert guide in script.output
    for term in ("gather_settled", "failure_code", "annotate heterogeneous", "256 KiB"):
        assert term in guide
    assert tools.query.calls == [] and tools.drop.calls == []


def test_discovery_returns_script_data(tmp_path: Path) -> None:
    provider = ScriptedProvider(
        [
            _script(
                "matches = await tool_search(query='lookup')\n"
                "detail = await tool_describe(name=matches['tools'][0]['name'])\n"
                "print(detail['input_schema']['required'])"
            ),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=_Tools().registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("discover in a script")]

    (result,) = _results(anyio.run(run))
    assert not result.is_error
    assert "['table']" in result.output


@pytest.mark.parametrize("name", ["mcp_search", "mcp_describe", "mcp_call"])
def test_custom_mcp_names_are_discoverable(tmp_path: Path, name: str) -> None:
    tools = _Tools()
    tools.lookup.name = name
    provider = ScriptedProvider([_call("tool_search", query=""), _done()])
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        codemode=True,
        mcp_tool_exposure="on_demand",
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("discover")]

    (result,) = _results(anyio.run(run))
    assert not result.is_error
    entries = json.loads(result.output)["tools"]
    assert any(entry["name"] == name and entry["namespace"] == "builtin" for entry in entries)


@pytest.mark.parametrize("exposure", ["direct", "auto", "on_demand"])
@pytest.mark.parametrize("presentation", ["codemode_only", "direct_and_codemode"])
def test_proxy_entries_keep_return_contract(
    tmp_path: Path, exposure: McpToolExposure, presentation: CodemodePresentation
) -> None:
    tools = _Tools()
    tools.query.name = "mcp__db__query-with-dash"
    tools.query.output_schema = {"type": "object", "properties": {"id": {"type": "integer"}}}
    tools.query.structured = {"id": 42}
    provider = ScriptedProvider(
        [
            _call("tool_describe", name=tools.query.name),
            _script(
                "detail = await tool_describe(name='mcp__db__query-with-dash')\n"
                "reply = await mcp_call(name=detail['name'], arguments={'table': 'current'})\n"
                "print(reply)"
            ),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        codemode_presentation=presentation,
        mcp_tool_exposure=exposure,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("inspect and call")]

    described, called = _results(anyio.run(run))
    assert not described.is_error and not called.is_error
    brief = next(t.description for t in provider.calls[0].tools if t.name == "codemode")
    assert "invocation=mcp_call" in brief
    assert "`mcp_call` returns text" in brief
    detail = json.loads(described.output)
    assert detail["invocation"] == "mcp_call"
    assert detail["callable_name"] == "mcp_call"
    assert detail["result_type"] == "text"
    assert detail["output_schema"] == tools.query.output_schema
    assert "mcp__db__query-with-dash:current" in called.output
    assert tools.query.calls == [{"table": "current"}]
    proxy = called.nested_calls[-1]
    assert (proxy.name, proxy.target) == ("mcp_call", tools.query.name)
    if exposure != "on_demand":
        assert "mcp_call" not in {tool.name for tool in provider.calls[0].tools}


@pytest.mark.parametrize("restriction", ["plan", "policy", "operation", "approval"])
def test_script_proxy_respects_scope(tmp_path: Path, restriction: str) -> None:
    tools = _Tools()
    tools.query.name = "mcp__db__read-rows"
    tools.drop.name = "mcp__db__drop-rows"
    provider = ScriptedProvider(
        [
            _script("await mcp_call(name='mcp__db__drop-rows', arguments={'table':'private'})"),
            _done(),
        ]
    )
    registry = tools.registry()
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tools=registry.specs(),
        tool_context=ToolContext(cwd=tmp_path),
        mode="plan" if restriction == "plan" else "build",
        tool_policy=ToolPolicy.allow_tool_names({tools.query.name})
        if restriction == "policy"
        else ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.require_approval(),
        mcp_tool_exposure="direct",
        codemode_presentation="codemode_only",
    )

    async def run() -> list[WispEvent]:
        allowed = frozenset({tools.query.name}) if restriction == "operation" else None
        return [event async for event in agent.run("try proxy", operation_tool_names=allowed)]

    (result,) = _results(anyio.run(run))
    assert result.is_error and not tools.drop.calls
    (child,) = result.nested_calls
    assert child.target == (tools.drop.name if restriction == "approval" else None)
    assert child.failure_code == (
        "approval_denied" if restriction == "approval" else "policy_denied"
    )


def test_script_proxy_leaves_custom_mcp_call_available(tmp_path: Path) -> None:
    tools = _Tools()
    tools.query.name = "mcp__db__read-rows"
    tools.lookup.name = "mcp_call"
    provider = ScriptedProvider([_call("mcp_call", table="local"), _done()])
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode_presentation="codemode_only",
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("call local")]

    assert agent.codemode_presentation_in_use() == "direct_and_codemode"
    assert agent.scriptable_mcp_tools() == (1, 2)
    assert agent.codemode_offered()
    (called,) = _results(anyio.run(run))
    assert not called.is_error and called.target is None
    assert tools.lookup.calls == [{"table": "local"}]
    brief = next(t.description for t in provider.calls[0].tools if t.name == "codemode")
    assert "mcp_call(name=" not in brief
    assert "`mcp_call` returns text" not in brief
    assert tools.query.name in {tool.name for tool in provider.calls[0].tools}


@pytest.mark.parametrize("legacy", [False, True])
def test_script_proxy_handles_keyword_parameters(tmp_path: Path, legacy: bool) -> None:
    tools = _Tools()
    if legacy:
        tools.lookup.name = "tool_search"
    tools.query.input_schema = {"properties": {"from": {"type": "string"}}, "required": ["from"]}
    provider = ScriptedProvider(
        [
            _script("await mcp_call(name='mcp__db__query', arguments={'from':'here'})"),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure="direct",
        codemode_presentation="codemode_only",
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("use keyword")]

    (called,) = _results(anyio.run(run))
    assert not called.is_error
    assert tools.query.calls == [{"from": "here"}]
    if legacy:
        brief = next(t.description for t in provider.calls[0].tools if t.name == "codemode")
        assert "tool or parameter names" in brief


@pytest.mark.parametrize("presentation", ["codemode_only", "direct_and_codemode"])
def test_script_bash_describes_only_child_operations(
    tmp_path: Path, presentation: CodemodePresentation
) -> None:
    from wisp.extensions.builtin import _BUILTIN_TOOL_PROMPTS
    from wisp.tools.shell.tool import BashTool

    registry = ToolRegistry()
    registry.register(BashTool(), prompt=_BUILTIN_TOOL_PROMPTS["bash"])
    provider = ScriptedProvider(
        [
            _call("tool_describe", name="bash"),
            _call(
                "tool_describe", name="bash", schema_path="/input_schema/properties/operation/enum"
            ),
            _script("await bash(operation='verify', steps=[{'command':'true'}])"),
            _script("await bash(operation='verify')"),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        codemode_presentation=presentation,
        tool_approval_policy=ToolApprovalPolicy.auto_commands(),
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("check")]

    detail, page, invalid, refused = _results(anyio.run(run))
    assert "verify" not in detail.output and "verify" not in page.output
    schema = json.loads(detail.output)["input_schema"]
    assert schema["properties"]["operation"]["enum"] == ["run", "start", "poll", "cancel"]
    assert len(schema["oneOf"]) == 4
    assert {"steps", "stop_on_failure"}.isdisjoint(schema["properties"])
    assert invalid.is_error and not invalid.nested_calls
    assert refused.is_error and "separate" in refused.output and "directly" not in refused.output
    request = provider.calls[0]
    if presentation == "codemode_only":
        assert not any("operation=verify" in m.content for m in request.messages)
    else:
        direct = next(tool for tool in request.tools if tool.name == "bash")
        assert "verify" in direct.input_schema["properties"]["operation"]["enum"]
        assert "operation=verify" in direct.description
    assert "steps" in BashTool.input_schema["properties"]


def test_proxy_recovery_uses_available_reader(tmp_path: Path) -> None:
    tools = _Tools()
    tools.query.name = "mcp__db__read-rows"
    provider = ScriptedProvider(
        [
            _script("await mcp_call(name='mcp__db__read-rows', arguments={})"),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        mcp_tool_exposure="direct",
        codemode_presentation="codemode_only",
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("recover")]

    (result,) = _results(anyio.run(run))
    assert result.is_error and "needs table" in result.output
    assert "mcp_describe" not in result.output
    assert not tools.query.calls


def test_large_catalog_keeps_prompt_bounded(tmp_path: Path) -> None:
    registry = ToolRegistry()
    for index in range(1000):
        registry.register(_Tool(f"lookup_{index}"))
    for index in range(20):
        registry.register(_McpTool(f"mcp__db__read-rows-{index}"))
    provider = ScriptedProvider([_done()])
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=registry,
        codemode=True,
        mcp_tool_exposure="direct",
    )

    async def run() -> None:
        async for _ in agent.run("hello"):
            pass

    anyio.run(run)
    offered = {tool.name: tool for tool in provider.calls[0].tools}
    assert len(offered["codemode"].description.encode()) < 5000
    assert "lookup_999" not in offered["codemode"].description
    assert "invocation=mcp_call" in offered["codemode"].description
    assert "mcp__db__read-rows" not in offered["codemode"].description


@pytest.mark.parametrize("context", ["fresh", "fork"])
def test_subagent_discovery_follows_context(tmp_path: Path, context: str) -> None:
    child = [_call("tool_search", query="lookup"), _done()] if context == "fork" else [_done()]
    provider = ScriptedProvider(
        [_call("spawn_agent", tasks=["inspect available tools"], context=context), *child, _done()]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=_Tools().registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        subagents=True,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("delegate inspection")]

    results = _results(anyio.run(run))
    assert results and all(not result.is_error for result in results)
    child_tools = {tool.name for tool in provider.calls[1].tools}
    assert ("tool_search" in child_tools) is (context == "fork")
    if context == "fork":
        assert provider.calls[1].tools == provider.calls[0].tools


def test_search_to_call_without_describe(tmp_path: Path) -> None:
    tools = _Tools()
    provider = ScriptedProvider(
        [
            _call("tool_search", query="lookup"),
            _script("await lookup(table='current')"),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
        codemode_presentation="codemode_only",
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("look up the current table")]

    search, called = _results(anyio.run(run))
    hit = json.loads(search.output)["tools"][0]
    assert hit["details"]["input_schema"]["required"] == ["table"]
    assert hit["details"]["result_type"] == "text"
    assert not called.is_error and tools.lookup.calls == [{"table": "current"}]
    prompt = " ".join(m.content for m in provider.calls[0].messages)
    assert "reuse" in prompt.lower() and "details" in prompt


@pytest.mark.parametrize(
    ("code", "expected_keys"),
    [
        (
            "hits = await tool_search(query='lookup')\n[t['description'] for t in hits['tools']]",
            ("summary", "details"),
        ),
        (
            "hits = await tool_search(query='lookup')\n"
            "[t['details']['summary'] for t in hits['tools'] if 'details' in t]",
            ("description", "required_args"),
        ),
    ],
    ids=["top-level-description", "details-summary"],
)
def test_tool_search_unknown_key_fails_preflight_with_hint(
    tmp_path: Path, code: str, expected_keys: tuple[str, ...]
) -> None:
    tools = _Tools()
    provider = ScriptedProvider([_script(code), _done()])
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("inspect search keys")]

    (result,) = _results(anyio.run(run))
    assert result.is_error
    assert "Script failed (type)" in result.output
    assert "invalid-key" in result.output
    assert "Codemode hint: Available keys for" in result.output
    for key in expected_keys:
        assert key in result.output
    assert "No tool calls." in result.output
    assert tools.lookup.calls == []


def test_tool_search_valid_optional_keys_run_in_script(tmp_path: Path) -> None:
    tools = _Tools()
    provider = ScriptedProvider(
        [
            _script(
                "hits = await tool_search(query='lookup')\n"
                "rows = [(t['name'], t['summary'], t.get('summary', ''), "
                "t['details']['description'] if 'details' in t else '') "
                "for t in hits['tools']]\n"
                "print(rows)"
            ),
            _done(),
        ]
    )
    agent = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path / "sessions"),
        tool_registry=tools.registry(),
        tool_context=ToolContext(cwd=tmp_path),
        codemode=True,
    )

    async def run() -> list[WispEvent]:
        return [event async for event in agent.run("read summary and details")]

    (result,) = _results(anyio.run(run))
    assert not result.is_error
    assert "lookup" in result.output
