"""Tests for MCP stdio startup, discovery, registration, and cleanup."""

from __future__ import annotations

import asyncio
import json
import sys
from collections.abc import AsyncIterator, Callable
from pathlib import Path
from typing import Any

import anyio
import pytest
from mcp.types import ListToolsResult
from mcp.types import Tool as McpToolDefinition
from pytest import MonkeyPatch

import wisp.mcp.runtime as mcp_runtime_module
from tests.support.paths import FIXTURES_DIR
from tests.support.rpc import InProcessRpcHost
from wisp.cli import application as cli_module
from wisp.cli.native_tui.launch import TuiOptions, _preflight_tui_options
from wisp.config.runtime import WispConfig
from wisp.events import ErrorEvent, KnownWispEvent, RpcCommandFinished, RpcMcpStatusReported
from wisp.mcp.config import McpServerConfig
from wisp.mcp.runtime import McpRuntime, _discover_tools
from wisp.mcp.tool import McpTool, mcp_tool_name
from wisp.rpc.commands import GetMcpStatusCommand
from wisp.rpc.host import InProcessOptions
from wisp.runtime.api import ExtensionAPI
from wisp.runtime.event_bus import EventBus
from wisp.runtime.extensions import build_runtime
from wisp.runtime.registry import ProviderRegistry, ToolRegistry


def _fixture_server(
    tmp_path: Path,
    *,
    name: str = "fixture",
    env: dict[str, str] | None = None,
    env_from: tuple[str, ...] = (),
) -> McpServerConfig:
    fixture = FIXTURES_DIR / "mcp_stdio_server.py"
    values = {
        "WISP_MCP_TEST_CLOSED_FILE": str(tmp_path / f"{name}-closed"),
        **(env or {}),
    }
    return McpServerConfig(
        name=name,
        command=sys.executable,
        args=("-u", str(fixture)),
        env=values,
        env_from=env_from,
    )


def _api() -> tuple[ExtensionAPI, ToolRegistry]:
    tools = ToolRegistry()
    return (
        ExtensionAPI(providers=ProviderRegistry(), tools=tools, events=EventBus()),
        tools,
    )


def _definition(name: str = "search", *, schema_type: str = "object") -> McpToolDefinition:
    return McpToolDefinition(
        name=name,
        description="Search records",
        inputSchema={"type": schema_type},
    )


def test_missing_forwarded_environment_skips_server_without_naming_variable(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    variable = "WISP_MCP_TEST_MISSING_SECRET"
    monkeypatch.delenv(variable, raising=False)
    server = _fixture_server(tmp_path, env_from=(variable,))

    async def scenario() -> tuple[tuple[str, ...], tuple[str, ...]]:
        runtime = await build_runtime(mcp_servers=(server,))
        try:
            return runtime.tools.names(), tuple(event.message for event in runtime.startup_events)
        finally:
            await runtime.aclose()

    names, messages = anyio.run(scenario)

    assert not any(name.startswith("mcp__fixture__") for name in names)
    assert messages == (
        "MCP server fixture is unavailable: a configured environment variable is unavailable",
    )
    assert variable not in messages[0]


class _PagedClient:
    def __init__(self, pages: dict[str | None, ListToolsResult]) -> None:
        self.pages = pages
        self.cursors: list[str | None] = []

    async def list_tools(self, *, cursor: str | None = None) -> ListToolsResult:
        self.cursors.append(cursor)
        return self.pages[cursor]


def test_discovery_follows_pagination() -> None:
    client = _PagedClient(
        {
            None: ListToolsResult(tools=[_definition("first")], nextCursor="page-2"),
            "page-2": ListToolsResult(tools=[_definition("second")]),
        }
    )

    definitions, definition_bytes = anyio.run(_discover_tools, client)  # type: ignore[arg-type]

    assert [definition.name for definition in definitions] == ["first", "second"]
    assert definition_bytes > 0
    assert client.cursors == [None, "page-2"]


@pytest.mark.parametrize(
    "pages",
    [
        {
            None: ListToolsResult(tools=[_definition("first")], nextCursor="repeat"),
            "repeat": ListToolsResult(tools=[_definition("second")], nextCursor="repeat"),
        },
        {
            None: ListToolsResult(tools=[_definition("duplicate")], nextCursor="next"),
            "next": ListToolsResult(tools=[_definition("duplicate")]),
        },
    ],
)
def test_discovery_rejects_repeated_cursors_and_duplicate_names(
    pages: dict[str | None, ListToolsResult],
) -> None:
    with pytest.raises(mcp_runtime_module._DiscoveryRejected):
        anyio.run(_discover_tools, _PagedClient(pages))  # type: ignore[arg-type]


class _RecordingClient:
    definitions = (_definition(),)
    instances: list[_RecordingClient] = []

    def __init__(self, *_args: object, **_kwargs: object) -> None:
        self.enter_task: asyncio.Task[Any] | None = None
        self.exit_task: asyncio.Task[Any] | None = None
        self.read_timeout_seconds = _kwargs.get("read_timeout_seconds")
        self.__class__.instances.append(self)

    async def __aenter__(self) -> _RecordingClient:
        self.enter_task = asyncio.current_task()
        return self

    async def __aexit__(self, *_args: object) -> None:
        self.exit_task = asyncio.current_task()

    async def list_tools(self, *, cursor: str | None = None) -> ListToolsResult:
        assert cursor is None
        return ListToolsResult(tools=list(self.definitions))

    async def call_tool(
        self,
        name: str,
        arguments: dict[str, Any] | None = None,
    ) -> object:
        raise AssertionError((name, arguments))


def test_native_http_server_uses_streamable_transport(monkeypatch: MonkeyPatch) -> None:
    _RecordingClient.instances.clear()
    transport = object()
    urls: list[str] = []

    def open_http(url: str, **_kwargs: object) -> object:
        urls.append(url)
        return transport

    monkeypatch.setattr(mcp_runtime_module, "Client", _RecordingClient)
    monkeypatch.setattr(mcp_runtime_module, "bounded_http_client", open_http)
    monkeypatch.setattr(
        mcp_runtime_module,
        "bounded_stdio_client",
        lambda *_args, **_kwargs: pytest.fail("HTTP server started a stdio transport"),
    )
    api, tools = _api()

    async def scenario() -> None:
        runtime = await McpRuntime.start(
            (McpServerConfig(name="docs", url="https://developers.openai.com/mcp"),),
            api=api,
            existing_tool_names=(),
        )
        await runtime.aclose()

    anyio.run(scenario)

    assert urls == ["https://developers.openai.com/mcp"]
    assert "mcp__docs__search" in tools.names()


def test_client_context_closes_in_its_owner_task_from_cross_task_shutdown(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _RecordingClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", _RecordingClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    api, tools = _api()

    async def scenario() -> None:
        runtime = await McpRuntime.start(
            (_fixture_server(tmp_path),),
            api=api,
            existing_tool_names=(),
        )
        await asyncio.create_task(runtime.aclose())

    anyio.run(scenario)

    client = _RecordingClient.instances[0]
    assert client.enter_task is client.exit_task
    assert client.read_timeout_seconds is None
    assert "mcp__fixture__search" in tools.names()


def test_one_invalid_definition_rejects_the_whole_server_catalog(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    class InvalidCatalogClient(_RecordingClient):
        definitions = (_definition("valid"), _definition("invalid", schema_type="string"))

    InvalidCatalogClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", InvalidCatalogClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    api, tools = _api()

    async def scenario() -> tuple[str, ...]:
        runtime = await McpRuntime.start(
            (_fixture_server(tmp_path),),
            api=api,
            existing_tool_names=(),
        )
        try:
            return tuple(diagnostic.code for diagnostic in runtime.diagnostics)
        finally:
            await runtime.aclose()

    diagnostics = anyio.run(scenario)

    assert diagnostics == ("invalid-tool",)
    assert tools.names() == ()


def test_catalog_collision_rejects_the_whole_server(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _RecordingClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", _RecordingClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    api, tools = _api()

    async def scenario() -> tuple[str, ...]:
        runtime = await McpRuntime.start(
            (_fixture_server(tmp_path),),
            api=api,
            existing_tool_names=("mcp__fixture__search",),
        )
        try:
            return tuple(diagnostic.code for diagnostic in runtime.diagnostics)
        finally:
            await runtime.aclose()

    diagnostics = anyio.run(scenario)

    assert diagnostics == ("name-collision",)
    assert tools.names() == ()


def test_aggregate_limit_rejects_later_server_atomically(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _RecordingClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", _RecordingClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    monkeypatch.setattr(mcp_runtime_module, "MAX_MCP_TOOLS", 1)
    api, tools = _api()

    async def scenario() -> tuple[tuple[str, ...], tuple[str, ...]]:
        runtime = await McpRuntime.start(
            (
                _fixture_server(tmp_path, name="alpha"),
                _fixture_server(tmp_path, name="beta"),
            ),
            api=api,
            existing_tool_names=(),
        )
        try:
            return tools.names(), tuple(
                f"{diagnostic.server_name}:{diagnostic.code}" for diagnostic in runtime.diagnostics
            )
        finally:
            await asyncio.gather(runtime.aclose(), runtime.aclose())

    names, diagnostics = anyio.run(scenario)

    assert names == ("mcp__alpha__search",)
    assert diagnostics == ("beta:resource-limit",)
    assert all(client.enter_task is client.exit_task for client in _RecordingClient.instances)


def test_timed_out_server_is_isolated_from_concurrent_healthy_server(
    monkeypatch: MonkeyPatch,
) -> None:
    class SelectiveClient(_RecordingClient):
        def __init__(self, transport: object, **kwargs: object) -> None:
            super().__init__(transport, **kwargs)
            self.command = transport.command  # type: ignore[attr-defined]

        async def __aenter__(self) -> SelectiveClient:
            if self.command == "hanging":
                await anyio.sleep_forever()
            await super().__aenter__()
            return self

    SelectiveClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", SelectiveClient)
    monkeypatch.setattr(
        mcp_runtime_module,
        "bounded_stdio_client",
        lambda parameters, **_kwargs: parameters,
    )
    api, tools = _api()

    async def scenario() -> tuple[str, ...]:
        runtime = await McpRuntime.start(
            (
                McpServerConfig(name="healthy", command="healthy"),
                McpServerConfig(name="slow", command="hanging", startup_timeout_seconds=0.01),
            ),
            api=api,
            existing_tool_names=(),
        )
        try:
            return tuple(
                f"{diagnostic.server_name}:{diagnostic.code}" for diagnostic in runtime.diagnostics
            )
        finally:
            await runtime.aclose()

    diagnostics = anyio.run(scenario)

    assert tools.names() == ("mcp__healthy__search",)
    assert diagnostics == ("slow:timeout",)


def test_shutdown_failure_is_generic_and_redacted(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    secret = "transport-secret"

    class FailingExitClient(_RecordingClient):
        async def __aexit__(self, *_args: object) -> None:
            await super().__aexit__(*_args)
            raise RuntimeError(secret)

    FailingExitClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", FailingExitClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    api, _tools = _api()

    async def scenario() -> RuntimeError:
        runtime = await McpRuntime.start(
            (_fixture_server(tmp_path),),
            api=api,
            existing_tool_names=(),
        )
        with pytest.raises(RuntimeError) as captured:
            await runtime.aclose()
        return captured.value

    error = anyio.run(scenario)

    assert str(error) == "Failed to close MCP runtime"
    assert secret not in str(error)
    assert error.__cause__ is None


def test_rpc_host_receives_nonfatal_startup_diagnostic(tmp_path: Path) -> None:
    server = McpServerConfig(name="broken", command=str(tmp_path / "missing-server"))
    config = WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,))

    async def scenario() -> ErrorEvent:
        harness = await InProcessRpcHost.start(
            config,
            options=InProcessOptions(
                startup_trusted=True,
                allowed_tools=("mcp__broken__search",),
            ),
        )
        try:
            event = await anext(harness.events())
            assert isinstance(event, ErrorEvent)
            return event
        finally:
            await harness.close()

    event = anyio.run(scenario)

    assert event.message == (
        "MCP server broken is unavailable: executable not found, check command and PATH"
    )


def test_rpc_host_reports_connected_mcp_server_and_registered_tools(tmp_path: Path) -> None:
    server = _fixture_server(tmp_path)
    config = WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,))

    async def scenario() -> RpcMcpStatusReported:
        harness = await InProcessRpcHost.start(
            config,
            options=InProcessOptions(startup_trusted=True),
        )
        try:
            await harness.send(GetMcpStatusCommand(id="mcp-1"))
            report: RpcMcpStatusReported | None = None
            async for event in harness.events():
                if isinstance(event, RpcMcpStatusReported):
                    report = event
                if isinstance(event, RpcCommandFinished) and event.command_id == "mcp-1":
                    assert event.ok is True
                    assert report is not None
                    return report
            raise AssertionError("MCP status command did not finish")
        finally:
            await harness.close()

    report = anyio.run(scenario)

    assert len(report.status.servers) == 1
    status = report.status.servers[0]
    assert status.name == "fixture"
    assert status.status == "connected"
    assert status.tool_names == (
        "mcp__fixture__echo",
        "mcp__fixture__runtime_environment",
    )
    # No `tool_safety` entries, so no tool is read-only.
    assert status.read_only_tool_names == ()
    assert status.error is None


@pytest.mark.parametrize(
    ("tool_safety", "read_only"),
    [
        ({"echo": "read"}, ("mcp__fixture__echo",)),
        ({"runtime_environment": "read"}, ("mcp__fixture__runtime_environment",)),
        # In the order the server lists them, whatever the order of the settings.
        (
            {"runtime_environment": "read", "echo": "read"},
            ("mcp__fixture__echo", "mcp__fixture__runtime_environment"),
        ),
        # `tool_safety` takes the server's own tool name, not Wisp's full one.
        ({"mcp__fixture__echo": "read"}, ()),
        ({"echo": "mutating"}, ()),
    ],
    ids=["marked", "not-first", "both-in-order", "full-name", "mutating"],
)
def test_reports_read_only_tools(
    tmp_path: Path, tool_safety: dict[str, str], read_only: tuple[str, ...]
) -> None:
    """The status names the tools `tool_safety` marks read-only, as the server started."""

    server = _fixture_server(tmp_path).model_copy(
        update={"tool_safety": tuple(tool_safety.items())}
    )

    async def scenario() -> tuple[str, ...]:
        api, _ = _api()
        runtime = await McpRuntime.start((server,), api=api, existing_tool_names=frozenset())
        try:
            return runtime.read_only_tool_names_for("fixture")
        finally:
            await runtime.aclose()

    assert anyio.run(scenario) == read_only


@pytest.mark.parametrize(
    ("hints", "tool_safety", "hinted"),
    [
        ({"echo": True}, {}, ("echo",)),
        ({"runtime_environment": True, "echo": True}, {}, ("echo", "runtime_environment")),
        # Only an explicit `true` hints; false, null and no annotations do not.
        ({"echo": False, "runtime_environment": None}, {}, ()),
        # A `tool_safety` entry, whatever it says, settles the tool.
        (
            {"echo": True, "runtime_environment": True},
            {"echo": "command"},
            ("runtime_environment",),
        ),
        ({"echo": True}, {"echo": "read"}, ()),
        # A hashed Wisp name maps back to the server's own name. A name `tool_safety`
        # cannot hold (the 129-character tool, always hinted) is never offered.
        ({"docs.search": True}, {}, ("docs.search",)),
    ],
    ids=["hinted", "in-order", "not-true", "explicit-command", "already-read", "odd-names"],
)
def test_hint_never_makes_a_tool_read_only(
    tmp_path: Path,
    hints: dict[str, bool | None],
    tool_safety: dict[str, str],
    hinted: tuple[str, ...],
) -> None:
    """A server's `readOnlyHint` is reported for the user to accept, never trusted."""

    env = {"WISP_MCP_TEST_READ_ONLY_HINTS": json.dumps(hints), "WISP_MCP_TEST_ODD_NAMES": "1"}
    server = _fixture_server(tmp_path, env=env).model_copy(
        update={"tool_safety": tuple(tool_safety.items())}
    )

    async def scenario() -> tuple[dict[str, str], dict[str, str]]:
        api, tools = _api()
        runtime = await McpRuntime.start((server,), api=api, existing_tool_names=frozenset())
        try:
            # A server that failed to start would hint nothing and pass vacuously.
            assert runtime.diagnostics == ()
            safety = {
                tool.remote_name: tool.safety for tool in tools.all() if isinstance(tool, McpTool)
            }
            return runtime.read_only_hints_for("fixture"), safety
        finally:
            await runtime.aclose()

    reported, safety = anyio.run(scenario)
    assert reported == {mcp_tool_name("fixture", remote): remote for remote in hinted}
    assert tuple(reported.values()) == hinted
    assert mcp_tool_name("fixture", "docs.search") != "mcp__fixture__docs.search"
    # Safety still comes from `tool_safety` alone, so a hinted tool still asks.
    assert len(safety) == 4
    assert safety == {remote: tool_safety.get(remote, "command") for remote in safety}


def test_registers_only_read_tools_as_parallel_safe(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    class MixedSafetyClient(_RecordingClient):
        definitions = (
            _definition("read_tool"),
            _definition("write_tool"),
            _definition("default_tool"),
            McpToolDefinition(
                name="hinted_tool",
                description="Hints read-only",
                inputSchema={"type": "object"},
                annotations={"readOnlyHint": True},
            ),
        )

    MixedSafetyClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", MixedSafetyClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    server = _fixture_server(tmp_path).model_copy(
        update={"tool_safety": (("read_tool", "read"), ("write_tool", "mutating"))}
    )
    api, tools = _api()

    async def scenario() -> dict[str, bool]:
        runtime = await McpRuntime.start((server,), api=api, existing_tool_names=())
        try:
            return {
                name: tools.execution_metadata_for(name).parallel_safe for name in tools.names()
            }
        finally:
            await runtime.aclose()

    assert anyio.run(scenario) == {
        "mcp__fixture__read_tool": True,
        "mcp__fixture__write_tool": False,
        "mcp__fixture__default_tool": False,
        "mcp__fixture__hinted_tool": False,
    }


def test_read_mcp_tools_overlap_inside_codemode(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    from mcp.types import CallToolResult, TextContent

    from wisp.coding.tool_execution import ConfiguredToolExecutor
    from wisp.providers.events import ToolCall
    from wisp.tools.approval import ToolApprovalPolicy
    from wisp.tools.codemode.calls import NestedCallResult
    from wisp.tools.codemode.tool import CodemodeTool
    from wisp.tools.context import ToolContext
    from wisp.tools.policy import ToolPolicy

    both_started = anyio.Event()
    started: list[str] = []
    max_running = 0
    running = 0

    class ConcurrentClient(_RecordingClient):
        definitions = (_definition("first"), _definition("second"))

        async def call_tool(
            self,
            name: str,
            arguments: dict[str, Any] | None = None,
        ) -> CallToolResult:
            nonlocal running, max_running
            running += 1
            max_running = max(max_running, running)
            started.append(name)
            try:
                if len(started) == 2:
                    both_started.set()
                with anyio.fail_after(2):
                    await both_started.wait()
                return CallToolResult(content=[TextContent(type="text", text=f"ok:{name}")])
            finally:
                running -= 1

    ConcurrentClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", ConcurrentClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    server = _fixture_server(tmp_path).model_copy(
        update={"tool_safety": (("first", "read"), ("second", "read"))}
    )
    api, tools = _api()

    async def scenario() -> str:
        runtime = await McpRuntime.start((server,), api=api, existing_tool_names=())
        try:
            executor = ConfiguredToolExecutor(
                registry=tools,
                context=ToolContext(cwd=tmp_path),
                policy=ToolPolicy.allow_all_tools(),
                approval_policy=ToolApprovalPolicy.approve_all(),
            )
            counter = 0

            async def call(name: str, arguments: dict[str, object]) -> NestedCallResult:
                nonlocal counter
                counter += 1
                return await executor.run_codemode(
                    ToolCall(call_id=f"nested-{counter}", name=name, arguments=arguments)
                )

            script = CodemodeTool(
                [tools.get("mcp__fixture__first"), tools.get("mcp__fixture__second")], call
            )
            result = await script.run(
                {"code": ("await gather_settled(mcp__fixture__first(), mcp__fixture__second())")},
                ToolContext(cwd=tmp_path),
            )
            return result.text
        finally:
            await runtime.aclose()

    text = anyio.run(scenario)
    assert "ok:first" in text and "ok:second" in text
    assert max_running == 2


def test_rpc_host_reports_read_only_tools(tmp_path: Path) -> None:
    """The MCP status a frontend reads names the tools `tool_safety` marks read-only."""

    server = _fixture_server(tmp_path).model_copy(
        update={"tool_safety": (("runtime_environment", "read"),)}
    )
    config = WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,))

    async def scenario() -> RpcMcpStatusReported:
        harness = await InProcessRpcHost.start(
            config,
            options=InProcessOptions(startup_trusted=True),
        )
        try:
            await harness.send(GetMcpStatusCommand(id="mcp-1"))
            async for event in harness.events():
                if isinstance(event, RpcMcpStatusReported):
                    return event
            raise AssertionError("MCP status was not reported")
        finally:
            await harness.close()

    (status,) = anyio.run(scenario).status.servers

    assert status.read_only_tool_names == ("mcp__fixture__runtime_environment",)


def test_rpc_host_reports_zero_tool_server_as_disconnected(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    class EmptyCatalogClient(_RecordingClient):
        definitions = ()

    EmptyCatalogClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", EmptyCatalogClient)
    monkeypatch.setattr(
        mcp_runtime_module, "bounded_stdio_client", lambda *_args, **_kwargs: object()
    )
    original_names = ToolRegistry.names

    def names_with_extension_tool(registry: ToolRegistry) -> tuple[str, ...]:
        return (*original_names(registry), "mcp__fixture__extension_tool")

    monkeypatch.setattr(ToolRegistry, "names", names_with_extension_tool)
    server = _fixture_server(tmp_path)
    config = WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,))

    async def scenario() -> RpcMcpStatusReported:
        harness = await InProcessRpcHost.start(
            config,
            options=InProcessOptions(startup_trusted=True),
        )
        try:
            await harness.send(GetMcpStatusCommand(id="mcp-1"))
            report: RpcMcpStatusReported | None = None
            async for event in harness.events():
                if isinstance(event, RpcMcpStatusReported):
                    report = event
                if isinstance(event, RpcCommandFinished) and event.command_id == "mcp-1":
                    assert report is not None
                    return report
            raise AssertionError("MCP status command did not finish")
        finally:
            await harness.close()

    report = anyio.run(scenario)

    assert report.status.servers[0].status == "disconnected"
    assert report.status.servers[0].tool_names == ()
    assert report.status.servers[0].error is None
    assert EmptyCatalogClient.instances[0].exit_task is not None


def test_rpc_host_downgrades_mcp_status_after_transport_disconnect(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    class DisconnectingClient(_RecordingClient):
        disconnect: Callable[[], None]

        def __init__(self, transport: object, **kwargs: object) -> None:
            super().__init__(transport, **kwargs)
            assert callable(transport)
            self.disconnect = transport

    DisconnectingClient.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", DisconnectingClient)

    def transport(
        *_args: object,
        on_disconnect: Callable[[], None],
        **_kwargs: object,
    ) -> Callable[[], None]:
        return on_disconnect

    monkeypatch.setattr(mcp_runtime_module, "bounded_stdio_client", transport)
    server = _fixture_server(tmp_path)
    config = WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,))

    async def next_report(
        harness: InProcessRpcHost,
        events: AsyncIterator[KnownWispEvent],
        command_id: str,
    ) -> RpcMcpStatusReported:
        await harness.send(GetMcpStatusCommand(id=command_id))
        report: RpcMcpStatusReported | None = None
        async for event in events:
            if isinstance(event, RpcMcpStatusReported) and event.command_id == command_id:
                report = event
            if isinstance(event, RpcCommandFinished) and event.command_id == command_id:
                assert report is not None
                return report
        raise AssertionError("MCP status command did not finish")

    async def scenario() -> tuple[RpcMcpStatusReported, RpcMcpStatusReported]:
        harness = await InProcessRpcHost.start(
            config,
            options=InProcessOptions(startup_trusted=True),
        )
        try:
            events = harness.events()
            connected = await next_report(harness, events, "mcp-connected")
            DisconnectingClient.instances[0].disconnect()
            disconnected = await next_report(harness, events, "mcp-disconnected")
            return connected, disconnected
        finally:
            await harness.close()

    connected, disconnected = anyio.run(scenario)

    assert connected.status.servers[0].status == "connected"
    assert disconnected.status.servers[0].status == "disconnected"
    assert disconnected.status.servers[0].tool_names == connected.status.servers[0].tool_names
    assert disconnected.status.servers[0].tool_names == ("mcp__fixture__search",)


def test_print_mode_renders_startup_diagnostic_without_failing(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    server = McpServerConfig(name="broken", command=str(tmp_path / "missing-server"))
    config = WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,))

    async def scenario() -> None:
        runtime = await build_runtime(mcp_servers=config.mcp_servers)
        try:
            await cli_module._run_print_with_runtime(
                "hello",
                config,
                runtime,
                allowed_tools=("mcp__broken__search",),
                trusted=True,
            )
        finally:
            await runtime.aclose()

    anyio.run(scenario)

    captured = capsys.readouterr()
    assert "MCP server broken is unavailable" in captured.err
    assert captured.out


def test_tui_preflight_accepts_configured_mcp_tool_without_starting_server(
    tmp_path: Path,
) -> None:
    server = McpServerConfig(name="docs", command=str(tmp_path / "must-not-start"))
    options = TuiOptions(
        config=WispConfig(provider="fake", session_dir=tmp_path, mcp_servers=(server,)),
        allowed_tools=("mcp__docs__search",),
    )

    anyio.run(_preflight_tui_options, options)

    assert not (tmp_path / "must-not-start").exists()


def test_startup_cancellation_during_backoff_does_not_relaunch(monkeypatch: MonkeyPatch) -> None:
    closed = anyio.Event()

    class FailedDiscovery(_RecordingClient):
        async def list_tools(self, *, cursor: str | None = None) -> ListToolsResult:
            raise TimeoutError

        async def __aexit__(self, *_args: object) -> None:
            await super().__aexit__(*_args)
            closed.set()

    FailedDiscovery.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", FailedDiscovery)
    monkeypatch.setattr(mcp_runtime_module, "_STARTUP_RETRY_DELAY_SECONDS", 60)
    api, tools = _api()

    async def scenario() -> None:
        with anyio.fail_after(3):
            task = asyncio.create_task(
                McpRuntime.start(
                    (McpServerConfig(name="slow", command="fixture"),),
                    api=api,
                    existing_tool_names=(),
                )
            )
            await closed.wait()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

    anyio.run(scenario)
    assert len(FailedDiscovery.instances) == 1
    assert tools.names() == ()


@pytest.mark.parametrize(
    ("error", "code", "attempts"),
    [
        (TimeoutError("private"), "discovery-timeout", 2),
        (ValueError("private"), "discovery-failed", 1),
        (mcp_runtime_module._DiscoveryRejected("invalid-discovery"), "invalid-discovery", 1),
    ],
)
def test_discovery_failure_is_reported_once(
    monkeypatch: MonkeyPatch, error: Exception, code: str, attempts: int
) -> None:
    class FailedDiscovery(_RecordingClient):
        async def list_tools(self, *, cursor: str | None = None) -> ListToolsResult:
            raise ExceptionGroup("private", [error])

    FailedDiscovery.instances.clear()
    monkeypatch.setattr(mcp_runtime_module, "Client", FailedDiscovery)
    monkeypatch.setattr(mcp_runtime_module, "_STARTUP_RETRY_DELAY_SECONDS", 0)
    api, tools = _api()

    async def scenario() -> None:
        runtime = await McpRuntime.start(
            (McpServerConfig(name="fixture", command="fixture"),), api=api, existing_tool_names=()
        )
        try:
            (diagnostic,) = runtime.diagnostics
            assert diagnostic.code == code
            assert "private" not in diagnostic.message
        finally:
            await runtime.aclose()

    anyio.run(scenario)
    assert len(FailedDiscovery.instances) == attempts
    assert tools.names() == ()
