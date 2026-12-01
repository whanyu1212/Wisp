"""Signing in to and out of MCP servers over RPC."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import anyio
import httpx
import pytest
from pytest import MonkeyPatch

from tests.mcp.test_http_transport import _mock_http
from tests.mcp.test_oauth import ISSUER, MCP_URL, _AuthorizationServer
from tests.support.rpc import InProcessRpcHost
from wisp.coding.session import CodingSession
from wisp.config.mcp_servers import (
    add_user_mcp_servers,
    load_user_mcp_servers,
    remove_user_mcp_server,
)
from wisp.config.runtime import WispConfig
from wisp.events import (
    RpcCommandFinished,
    RpcMcpLoginStarted,
    RpcMcpStatusReported,
    WispEvent,
)
from wisp.mcp.config import McpServerConfig
from wisp.mcp.credentials import McpTokenStore
from wisp.providers.fake import ScriptedProvider
from wisp.rpc.commands import LoginMcpServerCommand, LogoutMcpServerCommand
from wisp.rpc.coordinator import _RpcControlEvent, _RpcSessionState
from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection
from wisp.rpc.host import InProcessOptions
from wisp.rpc.protocol import CAPABILITY_CLIENT_OPENS_URLS
from wisp.runtime.extensions import build_runtime
from wisp.sessions.jsonl import JsonlSessionStore

_ALL_TOOLS = RpcToolSelection(all_tools=True, allow_read_tools=False, allowed_tools=())


def _approve(url: str) -> bool:
    """What the user's browser does: approve, then follow the redirect home."""

    query = {key: values[0] for key, values in parse_qs(urlsplit(url).query).items()}
    httpx.get(query["redirect_uri"], params={"code": "code-1", "state": query["state"]})
    return True


def _run(
    tmp_path: Path,
    store: McpTokenStore,
    *commands: object,
    cancel: bool = False,
    client_opens_urls: bool = False,
    on_login_started: Callable[[str], None] | None = None,
) -> list[WispEvent]:
    async def scenario() -> list[WispEvent]:
        servers_config = load_user_mcp_servers()
        runtime = await build_runtime(mcp_servers=servers_config, mcp_token_store=store)
        events: list[WispEvent] = []
        try:
            servers = RpcMcpServers(
                runtime=runtime,
                agent=CodingSession(
                    provider=ScriptedProvider(()), sessions=JsonlSessionStore(tmp_path)
                ),
                tool_selection=_ALL_TOOLS,
                revoke_session_tool_grants=lambda _prefix: None,
                client_opens_urls=client_opens_urls,
            )
            for command in commands:
                send, receive = anyio.create_memory_object_stream[_RpcControlEvent](1)
                async with anyio.create_task_group() as task_group:

                    def write_event(event: WispEvent) -> None:
                        events.append(event)
                        if on_login_started is not None and isinstance(event, RpcMcpLoginStarted):
                            task_group.start_soon(
                                anyio.to_thread.run_sync,
                                on_login_started,
                                event.authorization_url,
                            )

                    running = servers.start(
                        command,  # type: ignore[arg-type]
                        running_command=None,
                        session_state=_RpcSessionState(session=None, history=(), entry_count=0),
                        task_group=task_group,
                        send=send,
                        write_event=write_event,
                    )
                    assert running is not None
                    if cancel:
                        await anyio.sleep(0.2)
                        running.cancel_scope.cancel()
                    with anyio.fail_after(10):
                        await receive.receive()
        finally:
            await runtime.aclose()
        return events

    return anyio.run(scenario)


@pytest.fixture
def store(tmp_path: Path) -> McpTokenStore:
    return McpTokenStore(tmp_path / "mcp-auth.json")


@pytest.fixture
def linear(monkeypatch: MonkeyPatch) -> _AuthorizationServer:
    server = _AuthorizationServer()
    _mock_http(monkeypatch, server.handle)
    add_user_mcp_servers((McpServerConfig(name="linear", url=MCP_URL),))
    return server


def _statuses(events: list[WispEvent]) -> list[str | None]:
    return [
        server.sign_in
        for event in events
        if isinstance(event, RpcMcpStatusReported)
        for server in event.status.servers
    ]


def test_signing_in_opens_the_page_then_connects_and_signing_out_forgets_it(
    tmp_path: Path, store: McpTokenStore, linear: _AuthorizationServer, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setattr("wisp.rpc.handlers.mcp.webbrowser.open", _approve)

    events = _run(
        tmp_path,
        store,
        LoginMcpServerCommand(id="login", name="linear"),
        LogoutMcpServerCommand(id="logout", name="linear"),
    )

    started = [event for event in events if isinstance(event, RpcMcpLoginStarted)]
    assert len(started) == 1 and started[0].authorization_url.startswith(f"{ISSUER}/authorize?")
    assert _statuses(events) == ["signed_in", "required"]
    finished = [event for event in events if isinstance(event, RpcCommandFinished)]
    assert [(event.command_id, event.ok) for event in finished] == [
        ("login", True),
        ("logout", True),
    ]
    assert store.load("linear", MCP_URL) is None
    for event in events:
        assert "access-1" not in event.model_dump_json()


def test_a_cancelled_sign_in_saves_nothing(
    tmp_path: Path, store: McpTokenStore, linear: _AuthorizationServer, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setattr("wisp.rpc.handlers.mcp.webbrowser.open", lambda _url: True)

    events = _run(tmp_path, store, LoginMcpServerCommand(id="login", name="linear"), cancel=True)

    finished = [event for event in events if isinstance(event, RpcCommandFinished)]
    assert [(event.ok, event.error) for event in finished] == [(False, "Signing in was cancelled")]
    assert not store.path.exists()


def test_removing_a_server_forgets_its_sign_in(
    tmp_path: Path, store: McpTokenStore, linear: _AuthorizationServer, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setattr("wisp.rpc.handlers.mcp.webbrowser.open", _approve)
    home_store = McpTokenStore()
    _run(tmp_path, home_store, LoginMcpServerCommand(id="login", name="linear"))
    assert home_store.load("linear", MCP_URL) is not None

    remove_user_mcp_server("linear")

    assert home_store.load("linear", MCP_URL) is None


def test_a_server_whose_sign_in_cannot_be_forgotten_is_not_removed() -> None:
    from wisp.config.mcp_servers import McpSettingsError

    add_user_mcp_servers((McpServerConfig(name="linear", url=MCP_URL),))
    unreadable = McpTokenStore().path
    unreadable.parent.mkdir(parents=True, exist_ok=True)
    unreadable.write_text("not json", encoding="utf-8")
    unreadable.chmod(0o600)

    with pytest.raises(McpSettingsError, match="was not removed"):
        remove_user_mcp_server("linear")

    assert [server.name for server in load_user_mcp_servers()] == ["linear"]


def test_client_opens_urls_skips_backend_browser_launch(
    tmp_path: Path, store: McpTokenStore, linear: _AuthorizationServer, monkeypatch: MonkeyPatch
) -> None:
    def fail_browser_open(_url: str) -> bool:
        raise AssertionError("backend must not open browser when client_opens_urls is negotiated")

    monkeypatch.setattr("wisp.rpc.handlers.mcp.webbrowser.open", fail_browser_open)
    observed_urls: list[str] = []

    def frontend_handles_url(url: str) -> None:
        observed_urls.append(url)
        _approve(url)

    events = _run(
        tmp_path,
        store,
        LoginMcpServerCommand(id="login", name="linear"),
        client_opens_urls=True,
        on_login_started=frontend_handles_url,
    )

    started = [event for event in events if isinstance(event, RpcMcpLoginStarted)]
    assert len(started) == 1 and started[0].authorization_url.startswith(f"{ISSUER}/authorize?")
    assert observed_urls == [started[0].authorization_url]
    assert _statuses(events) == ["signed_in"]


@pytest.mark.parametrize(
    ("negotiated_capabilities", "expects_backend_browser"),
    [
        ((), True),
        ((CAPABILITY_CLIENT_OPENS_URLS,), False),
    ],
)
def test_rpc_host_create_propagates_client_opens_urls_capability(
    tmp_path: Path,
    store: McpTokenStore,
    linear: _AuthorizationServer,
    monkeypatch: MonkeyPatch,
    negotiated_capabilities: tuple[str, ...],
    expects_backend_browser: bool,
) -> None:
    browser_urls: list[str] = []

    def fake_browser_open(url: str) -> bool:
        browser_urls.append(url)
        return _approve(url)

    monkeypatch.setattr("wisp.rpc.handlers.mcp.webbrowser.open", fake_browser_open)

    async def scenario() -> list[WispEvent]:
        runtime = await build_runtime(
            mcp_servers=load_user_mcp_servers(),
            mcp_token_store=store,
        )
        harness: InProcessRpcHost | None = None
        events: list[WispEvent] = []
        try:
            harness = await InProcessRpcHost.start(
                WispConfig(provider="fake", session_dir=tmp_path),
                runtime=runtime,
                options=InProcessOptions(
                    startup_trusted=True,
                    project_context_root=tmp_path,
                    cwd=tmp_path,
                    negotiated_capabilities=negotiated_capabilities,
                ),
            )
            stream = harness.events()
            async with anyio.create_task_group() as task_group:
                await harness.send(LoginMcpServerCommand(id="login", name="linear"))
                with anyio.fail_after(10):
                    async for event in stream:
                        events.append(event)
                        if not expects_backend_browser and isinstance(event, RpcMcpLoginStarted):
                            task_group.start_soon(
                                anyio.to_thread.run_sync,
                                _approve,
                                event.authorization_url,
                            )
                        if isinstance(event, RpcCommandFinished) and event.command_id == "login":
                            assert event.ok, event.error
                            break
        finally:
            if harness is not None:
                await harness.close()
            else:
                await runtime.aclose()
        return events

    events = anyio.run(scenario)
    started = [event for event in events if isinstance(event, RpcMcpLoginStarted)]
    assert len(started) == 1 and started[0].authorization_url.startswith(f"{ISSUER}/authorize?")
    assert (browser_urls == [started[0].authorization_url]) is expects_backend_browser
    assert _statuses(events) == ["signed_in"]
