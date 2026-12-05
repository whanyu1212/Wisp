"""RPC host transition tests for trust-gated project-scoped plugins and MCP servers."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from collections.abc import AsyncIterator
from pathlib import Path
from typing import Any

import anyio
import pytest

import wisp.plugins.manager as manager_module
from tests.support.cli import _read_rpc_test_handshake
from tests.support.paths import FIXTURES_DIR
from tests.support.rpc import InProcessRpcHost
from wisp.cli import rpc
from wisp.config.runtime import WispConfig
from wisp.events import (
    ErrorEvent,
    KnownWispEvent,
    McpStatusUpdated,
    PluginsCatalogUpdated,
    RpcCommandFinished,
    RpcMcpStatusReported,
    RpcPluginsReported,
    SkillCatalogUpdated,
    WispEvent,
)
from wisp.plugins import project as project_module
from wisp.plugins.fetch import fetch_git_repo as real_fetch_git_repo
from wisp.plugins.manager import PluginManager
from wisp.plugins.mcp import discover_installed_plugin_mcp_servers, discover_plugin_mcp_servers
from wisp.providers.events import ProviderResponseCompleted, ProviderResponseStarted
from wisp.providers.fake import ScriptedProvider
from wisp.rpc.commands import (
    AddPluginMarketplaceCommand,
    ChangeDirectoryCommand,
    ForgetTrustCommand,
    GetMcpStatusCommand,
    GetPluginsCommand,
    MarkMcpToolsReadOnlyCommand,
    ParsedRpcCommand,
    PromptCommand,
    RemoveMcpServerCommand,
    RpcCommand,
    RpcCommandAdapter,
    SetMcpServerEnabledCommand,
    SetPluginEnabledCommand,
    SetPluginMcpServerApprovedCommand,
    SetTrustCommand,
)
from wisp.rpc.configuration import _ConfigOverrides
from wisp.rpc.coordinator import _RpcInputClosed, _RpcInputCommand
from wisp.rpc.host import InProcessOptions, build_session_runtime
from wisp.trust.records import record_trust


def _write_json(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2), encoding="utf-8")


def _setup_local_project(
    project: Path,
    *,
    marketplace_name: str,
    plugin_name: str,
    skill_name: str,
    mcp_server_name: str,
    closed_marker: Path,
) -> Path:
    project.mkdir(parents=True, exist_ok=True)
    market_dir = project / ".wisp-marketplace"
    plugin_dir = market_dir / "plugins" / plugin_name
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": marketplace_name,
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {
                    "name": plugin_name,
                    "source": f"./{plugin_name}",
                    "description": f"{plugin_name} local plugin",
                }
            ],
        },
    )
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": plugin_name, "version": "1.0.0"},
    )
    skill_path = plugin_dir / "skills" / skill_name / "SKILL.md"
    skill_path.parent.mkdir(parents=True, exist_ok=True)
    skill_path.write_text(
        f"---\ndescription: Skill {plugin_name}:{skill_name}\n---\nInstructions.\n",
        encoding="utf-8",
    )
    _write_json(
        plugin_dir / ".mcp.json",
        {
            "mcpServers": {
                mcp_server_name: {
                    "command": sys.executable,
                    "args": ["-u", str(FIXTURES_DIR / "mcp_stdio_server.py")],
                    "env": {"WISP_MCP_TEST_CLOSED_FILE": str(closed_marker)},
                }
            }
        },
    )
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                marketplace_name: {"source": {"source": "directory", "path": "./.wisp-marketplace"}}
            },
            "enabledPlugins": {f"{plugin_name}@{marketplace_name}": True},
        },
    )
    return plugin_dir


def _preapprove_project_mcp(
    *,
    home_dir: Path,
    project: Path,
    plugin_id: str,
    server_name: str,
) -> None:
    manager = PluginManager(home_dir=home_dir)
    status = manager.inspect_project_plugins(project, trusted=True)
    local_plugin = next(p for p in status.local_plugins if p.plugin_id == plugin_id)
    specs, _ = discover_plugin_mcp_servers(
        Path(local_plugin.plugin_dir),
        data_dir=Path(local_plugin.data_dir),
        declared_files=local_plugin.inventory.mcp_config_files,
        inline_mcp=local_plugin.inventory.inline_mcp_servers,
        plugin_id=plugin_id,
    )
    target = next(spec for spec in specs if spec.server_name == server_name)
    manager.approve_project_plugin_mcp_server(
        project,
        plugin_id,
        server_name,
        trusted=True,
        expected=target.launch,
        home_dir=home_dir,
    )


async def _send_command(
    harness: InProcessRpcHost,
    stream: AsyncIterator[KnownWispEvent],
    command: RpcCommand,
) -> list[WispEvent]:
    assert command.id is not None
    await harness.send(command)
    events: list[WispEvent] = []
    with anyio.fail_after(15):
        async for event in stream:
            events.append(event)
            if isinstance(event, RpcCommandFinished) and event.command_id == command.id:
                return events
    raise AssertionError(f"Command {command.id} did not finish")


def test_rpc_trust_and_forget_trust_refresh_project_plugins_skills_and_mcp(
    tmp_path: Path,
) -> None:
    home = Path.home()
    project = tmp_path / "project-a"
    _setup_local_project(
        project,
        marketplace_name="repo-m",
        plugin_name="plug-a",
        skill_name="check",
        mcp_server_name="mcp-a",
        closed_marker=tmp_path / "mcp-a-closed",
    )
    _preapprove_project_mcp(
        home_dir=home,
        project=project,
        plugin_id="plug-a@repo-m",
        server_name="mcp-a",
    )

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            # Starts untrusted: zero project plugins or project MCP servers active.
            init_plugins = await _send_command(harness, stream, GetPluginsCommand(id="get-0"))
            init_reported = next(
                e for e in init_plugins if hasattr(e, "snapshot") and e.command_id == "get-0"
            )
            assert init_reported.snapshot.project_trusted is False
            assert init_reported.snapshot.plugins == ()

            # Flip trust to True -> activates project plugin skills, catalog, and approved MCP.
            trust_events = await _send_command(
                harness, stream, SetTrustCommand(id="trust-1", trusted=True)
            )
            skill_evt = [e for e in trust_events if isinstance(e, SkillCatalogUpdated)][-1]
            assert any(
                entry.name == "plug-a:check" and entry.source == "project:plugin"
                for entry in skill_evt.catalog.entries
            )
            plugin_evt = [e for e in trust_events if isinstance(e, PluginsCatalogUpdated)][-1]
            assert plugin_evt.snapshot.project_trusted is True
            assert [p.plugin_id for p in plugin_evt.snapshot.plugins] == ["plug-a@repo-m"]
            assert plugin_evt.snapshot.plugins[0].scope == "project"
            mcp_evt = [e for e in trust_events if isinstance(e, McpStatusUpdated)][-1]
            assert [srv.name for srv in mcp_evt.status.servers] == ["mcp-a"]
            assert mcp_evt.status.servers[0].error is None

            # Forget trust -> removes project plugin skills, catalog entries, and MCP server.
            forget_events = await _send_command(harness, stream, ForgetTrustCommand(id="forget-1"))
            skill_after = [e for e in forget_events if isinstance(e, SkillCatalogUpdated)][-1]
            assert not any(entry.name == "plug-a:check" for entry in skill_after.catalog.entries)
            plugin_after = [e for e in forget_events if isinstance(e, PluginsCatalogUpdated)][-1]
            assert plugin_after.snapshot.project_trusted is False
            assert plugin_after.snapshot.plugins == ()
            mcp_after = [e for e in forget_events if isinstance(e, McpStatusUpdated)][-1]
            assert mcp_after.status.servers == ()
        finally:
            await harness.close()

    anyio.run(scenario)


def test_rpc_resumed_session_with_deferred_mcp_connect_reconciles_moved_project(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import io
    from contextlib import redirect_stdout

    home = Path.home()
    project_a = tmp_path / "project-a"
    project_b = tmp_path / "project-b"
    project_c = tmp_path / "project-c"

    _setup_local_project(
        project_a,
        marketplace_name="mkt-a",
        plugin_name="plug-a",
        skill_name="alpha",
        mcp_server_name="srv-a",
        closed_marker=tmp_path / "srv-a-closed",
    )
    _setup_local_project(
        project_b,
        marketplace_name="mkt-b",
        plugin_name="plug-b",
        skill_name="beta",
        mcp_server_name="srv-b",
        closed_marker=tmp_path / "srv-b-closed",
    )
    _setup_local_project(
        project_c,
        marketplace_name="mkt-c",
        plugin_name="plug-c",
        skill_name="gamma",
        mcp_server_name="srv-c",
        closed_marker=tmp_path / "srv-c-closed",
    )

    record_trust(project_a, True)
    record_trust(project_c, True)
    # project_b remains untrusted even though srv-b is pre-approved here.
    _preapprove_project_mcp(
        home_dir=home, project=project_a, plugin_id="plug-a@mkt-a", server_name="srv-a"
    )
    _preapprove_project_mcp(
        home_dir=home, project=project_b, plugin_id="plug-b@mkt-b", server_name="srv-b"
    )
    _preapprove_project_mcp(
        home_dir=home, project=project_c, plugin_id="plug-c@mkt-c", server_name="srv-c"
    )

    def _create_saved_session_in(target_dir: Path, session_dir: Path) -> None:
        async def save() -> None:
            harness = await InProcessRpcHost.from_environment(
                provider="fake",
                session_dir=session_dir,
                options=InProcessOptions(cwd=project_a, project_context_root=project_a),
            )
            stream = harness.events()
            try:
                await _send_command(harness, stream, PromptCommand(id="seed", prompt="hi"))
                await _send_command(
                    harness, stream, ChangeDirectoryCommand(id="cd-seed", path=str(target_dir))
                )
            finally:
                await harness.close()

        anyio.run(save)

    def _run_resumed_from_project_a(
        session_dir: Path, *, include_prompt: bool
    ) -> list[dict[str, Any]]:
        monkeypatch.chdir(project_a)
        monkeypatch.setenv("WISP_PROVIDER", "scripted")
        monkeypatch.setenv("WISP_MODEL", "")
        config = WispConfig.from_env(
            provider="scripted",
            session_dir=session_dir,
            project_dir=project_a,
            trusted=True,
        )

        async def build_deferred(
            cfg: WispConfig,
            *,
            project_root: Path | None = None,
            trusted: bool = False,
            **_extra: object,
        ) -> Any:
            rt = await build_session_runtime(
                cfg,
                connect_mcp=False,
                project_root=project_root if project_root is not None else project_a,
                trusted=trusted,
            )
            rt.providers.register(
                ScriptedProvider(
                    [
                        [
                            ProviderResponseStarted(model="scripted"),
                            ProviderResponseCompleted(content="ok"),
                        ]
                    ]
                )
            )
            return rt

        async def send_commands(send: Any, _stop_reader: Any, _write_event: Any) -> None:
            payloads: list[dict[str, object]] = [{"id": "m1", "type": "get_mcp_status"}]
            if include_prompt:
                payloads = [{"id": "p1", "type": "prompt", "prompt": "check"}, *payloads]
            async with send:
                for payload in payloads:
                    cmd = RpcCommandAdapter.validate_python(payload)
                    await send.send(
                        _RpcInputCommand(ParsedRpcCommand.from_known(cmd, payload=payload))
                    )
                await send.send(_RpcInputClosed())

        with monkeypatch.context() as mp:
            mp.setattr(rpc, "build_session_runtime", build_deferred)
            mp.setattr(rpc, "_read_rpc_stdin", send_commands)
            mp.setattr(rpc._rpc_transport, "read_rpc_stdin_handshake", _read_rpc_test_handshake)
            buf = io.StringIO()

            async def run() -> None:
                with redirect_stdout(buf):
                    await rpc._run_rpc(
                        config,
                        all_tools=True,
                        continue_latest=True,
                        startup_trusted=True,
                        config_overrides=_ConfigOverrides(
                            provider="scripted", session_dir=session_dir
                        ),
                        project_context_root=project_a,
                    )

            anyio.run(run)
        return [json.loads(line) for line in buf.getvalue().splitlines() if line]

    # Case 1: launch in trusted A, resume untrusted B -> neither srv-a nor srv-b connects.
    sessions_b = tmp_path / "sessions-b"
    _create_saved_session_in(project_b, sessions_b)
    events_b = _run_resumed_from_project_a(sessions_b, include_prompt=False)
    mcp_b = next(e for e in events_b if e["type"] == "rpc.mcp" and e["command_id"] == "m1")
    assert mcp_b["status"]["servers"] == []
    assert not any(
        e["type"] == "mcp.status.updated"
        and any(srv["name"] == "srv-a" for srv in e["status"]["servers"])
        for e in events_b
    )

    # Case 2: launch in trusted A, resume session from trusted C -> srv-c connects, srv-a does not.
    sessions_c = tmp_path / "sessions-c"
    _create_saved_session_in(project_c, sessions_c)
    events_c = _run_resumed_from_project_a(sessions_c, include_prompt=True)
    mcp_c = next(e for e in events_c if e["type"] == "rpc.mcp" and e["command_id"] == "m1")
    assert [srv["name"] for srv in mcp_c["status"]["servers"]] == ["srv-c"]
    assert mcp_c["status"]["servers"][0].get("error") is None
    assert not any(
        e["type"] == "mcp.status.updated"
        and any(srv["name"] == "srv-a" for srv in e["status"]["servers"])
        for e in events_c
    )


def test_rpc_mcp_commands_and_plugin_overrides_and_ambiguous_specs(
    tmp_path: Path,
) -> None:
    home = Path.home()
    manager = PluginManager(home_dir=home)

    # Create two user plugins (`user-off` and `shared`), install both, disable user-off globally.
    user_market = tmp_path / "user-market"
    for pname, srv_name in (("user-off", "user-off-srv"), ("shared", "shared-srv")):
        pdir = user_market / "plugins" / pname
        _write_json(pdir / ".claude-plugin" / "plugin.json", {"name": pname, "version": "1.0.0"})
        _write_json(
            pdir / ".mcp.json",
            {
                "mcpServers": {
                    srv_name: {
                        "command": sys.executable,
                        "args": ["-u", str(FIXTURES_DIR / "mcp_stdio_server.py")],
                        "env": {"WISP_MCP_TEST_CLOSED_FILE": str(tmp_path / f"{srv_name}-closed")},
                    }
                }
            },
        )
    _write_json(
        user_market / ".claude-plugin" / "marketplace.json",
        {
            "name": "user-m",
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {"name": "user-off", "source": "./user-off"},
                {"name": "shared", "source": "./shared"},
            ],
        },
    )
    manager.add_marketplace(str(user_market))
    manager.install_plugin("user-off@user-m")
    manager.install_plugin("shared@user-m")
    off_rec = manager.store.load_installed_plugins().plugins["user-off@user-m"]
    off_specs, _ = discover_installed_plugin_mcp_servers(off_rec)
    manager.approve_plugin_mcp_server(
        "user-off@user-m", "user-off-srv", expected=off_specs[0].launch
    )
    manager.set_plugin_enabled("user-off@user-m", enabled=False)

    # Setup trusted project with repo-local plugins and project override enabling user-off.
    project = tmp_path / "project"
    _setup_local_project(
        project,
        marketplace_name="repo-m",
        plugin_name="repo-plug",
        skill_name="check",
        mcp_server_name="repo-srv",
        closed_marker=tmp_path / "repo-srv-closed",
    )
    shared_dir = project / ".wisp-marketplace" / "plugins" / "shared"
    _write_json(
        shared_dir / ".claude-plugin" / "plugin.json", {"name": "shared", "version": "1.0.0"}
    )
    _write_json(
        shared_dir / ".mcp.json",
        {
            "mcpServers": {
                "repo-shared-srv": {
                    "command": sys.executable,
                    "args": ["-u", str(FIXTURES_DIR / "mcp_stdio_server.py")],
                }
            }
        },
    )
    _write_json(
        project / ".wisp-marketplace" / ".claude-plugin" / "marketplace.json",
        {
            "name": "repo-m",
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {"name": "repo-plug", "source": "./repo-plug"},
                {"name": "shared", "source": "./shared"},
            ],
        },
    )
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "repo-m": {"source": {"source": "directory", "path": "./.wisp-marketplace"}}
            },
            "enabledPlugins": {
                "repo-plug@repo-m": True,
                "shared@repo-m": True,
                "user-off@user-m": True,
            },
        },
    )
    record_trust(project, True)
    _preapprove_project_mcp(
        home_dir=home, project=project, plugin_id="repo-plug@repo-m", server_name="repo-srv"
    )
    manager.approve_project_plugin_mcp_server(
        project,
        "user-off@user-m",
        "user-off-srv",
        trusted=True,
        expected=off_specs[0].launch,
        home_dir=home,
    )

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            # 1. Both repo-srv and user-off-srv start active.
            mcp0 = await _send_command(harness, stream, GetMcpStatusCommand(id="mcp-0"))
            rep0 = next(e for e in mcp0 if isinstance(e, RpcMcpStatusReported))
            assert sorted(s.name for s in rep0.status.servers) == ["repo-srv", "user-off-srv"]

            # 2. MarkMcpToolsReadOnly & RemoveMcpServer recognize repo-srv as plugin-owned.
            ro_evts = await _send_command(
                harness,
                stream,
                MarkMcpToolsReadOnlyCommand(id="ro-1", name="repo-srv", tool_names=("echo",)),
            )
            ro_fin = next(e for e in ro_evts if isinstance(e, RpcCommandFinished))
            assert ro_fin.ok is False and "repo-plug@repo-m" in (ro_fin.error or "")

            rm_evts = await _send_command(
                harness, stream, RemoveMcpServerCommand(id="rm-1", name="repo-srv")
            )
            rm_fin = next(e for e in rm_evts if isinstance(e, RpcCommandFinished))
            assert rm_fin.ok is False and "repo-plug@repo-m" in (rm_fin.error or "")

            # 3. Disabling via /mcp revokes project-approvals.json and stops both.
            dis1 = await _send_command(
                harness,
                stream,
                SetMcpServerEnabledCommand(id="dis-1", name="user-off-srv", enabled=False),
            )
            dis1_rep = next(e for e in dis1 if isinstance(e, RpcMcpStatusReported))
            assert [s.name for s in dis1_rep.status.servers] == ["repo-srv"]

            dis2 = await _send_command(
                harness,
                stream,
                SetMcpServerEnabledCommand(id="dis-2", name="repo-srv", enabled=False),
            )
            dis2_rep = next(e for e in dis2 if isinstance(e, RpcMcpStatusReported))
            assert dis2_rep.status.servers == ()

            # 4. SetPluginEnabledCommand rejects project-overridden user plugins cleanly.
            tog = await _send_command(
                harness,
                stream,
                SetPluginEnabledCommand(id="tog-1", spec="user-off@user-m", enabled=False),
            )
            tog_fin = next(e for e in tog if isinstance(e, RpcCommandFinished))
            assert tog_fin.ok is False and "project settings" in (tog_fin.error or "")

            # 5. Ambiguous short name `shared` raises ambiguity error on MCP approve/revoke.
            amb = await _send_command(
                harness,
                stream,
                SetPluginMcpServerApprovedCommand(
                    id="amb-1", spec="shared", server_name="shared-srv", approved=False
                ),
            )
            amb_fin = next(e for e in amb if isinstance(e, RpcCommandFinished))
            assert amb_fin.ok is False and "Multiple plugins match" in (amb_fin.error or "")
        finally:
            await harness.close()

    anyio.run(scenario)


def test_rpc_cd_transitions_refresh_project_plugins_skills_and_mcp(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    home = Path.home()

    project_a = tmp_path / "project-a"
    project_b = tmp_path / "project-b"
    project_c = tmp_path / "project-c"

    _setup_local_project(
        project_a,
        marketplace_name="mkt-a",
        plugin_name="plug-a",
        skill_name="alpha",
        mcp_server_name="srv-a",
        closed_marker=tmp_path / "srv-a-closed",
    )
    _setup_local_project(
        project_b,
        marketplace_name="mkt-b",
        plugin_name="plug-b",
        skill_name="beta",
        mcp_server_name="srv-b",
        closed_marker=tmp_path / "srv-b-closed",
    )
    _setup_local_project(
        project_c,
        marketplace_name="mkt-c",
        plugin_name="plug-c",
        skill_name="gamma",
        mcp_server_name="srv-c",
        closed_marker=tmp_path / "srv-c-closed",
    )

    record_trust(project_a, True)
    record_trust(project_c, True)
    # Leave project_b untrusted.

    _preapprove_project_mcp(
        home_dir=home,
        project=project_a,
        plugin_id="plug-a@mkt-a",
        server_name="srv-a",
    )
    _preapprove_project_mcp(
        home_dir=home,
        project=project_c,
        plugin_id="plug-c@mkt-c",
        server_name="srv-c",
    )

    read_calls: list[Path] = []
    real_read = project_module._read_bounded_json

    def _spy_read(
        path: Path, *args: object, **kwargs: object
    ) -> tuple[dict[str, object] | None, object | None]:
        read_calls.append(path)
        return real_read(path, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(project_module, "_read_bounded_json", _spy_read)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project_a, project_context_root=project_a),
        )
        stream = harness.events()
        try:
            # Verify initial Project A active plugin + MCP.
            init_plugins = await _send_command(harness, stream, GetPluginsCommand(id="get-a"))
            init_rep = next(
                e for e in init_plugins if hasattr(e, "snapshot") and e.command_id == "get-a"
            )
            assert [p.plugin_id for p in init_rep.snapshot.plugins] == ["plug-a@mkt-a"]

            # Wait briefly / check MCP is active on Project A by checking reload after cd.
            read_calls.clear()

            # 1. /cd Trusted A -> Untrusted B: clears A, never reads B's settings.
            cd_b = await _send_command(
                harness, stream, ChangeDirectoryCommand(id="cd-b", path=str(project_b))
            )
            assert all(not p.is_relative_to(project_b) for p in read_calls)
            skill_b = [e for e in cd_b if isinstance(e, SkillCatalogUpdated)][-1]
            assert not any(
                entry.name in {"plug-a:alpha", "plug-b:beta"} for entry in skill_b.catalog.entries
            )
            plugin_b = [e for e in cd_b if isinstance(e, PluginsCatalogUpdated)][-1]
            assert plugin_b.snapshot.project_trusted is False
            assert plugin_b.snapshot.plugins == ()
            mcp_b = [e for e in cd_b if isinstance(e, McpStatusUpdated)][-1]
            assert mcp_b.status.servers == ()

            # 2. /cd Untrusted B -> Trusted C: activates C's plugin skill & MCP cleanly.
            cd_c = await _send_command(
                harness, stream, ChangeDirectoryCommand(id="cd-c", path=str(project_c))
            )
            skill_c = [e for e in cd_c if isinstance(e, SkillCatalogUpdated)][-1]
            assert any(
                entry.name == "plug-c:gamma" and entry.source == "project:plugin"
                for entry in skill_c.catalog.entries
            )
            plugin_c = [e for e in cd_c if isinstance(e, PluginsCatalogUpdated)][-1]
            assert plugin_c.snapshot.project_trusted is True
            assert [p.plugin_id for p in plugin_c.snapshot.plugins] == ["plug-c@mkt-c"]
            mcp_c = [e for e in cd_c if isinstance(e, McpStatusUpdated)][-1]
            assert [srv.name for srv in mcp_c.status.servers] == ["srv-c"]
            assert mcp_c.status.servers[0].error is None
        finally:
            await harness.close()

    anyio.run(scenario)


def test_rpc_transition_stops_stale_project_mcp_on_malformed_user_settings(
    tmp_path: Path,
) -> None:
    home = Path.home()
    project = tmp_path / "project-a"
    _setup_local_project(
        project,
        marketplace_name="mkt-a",
        plugin_name="plug-a",
        skill_name="check",
        mcp_server_name="srv-a",
        closed_marker=tmp_path / "srv-a-closed",
    )
    record_trust(project, True)
    _preapprove_project_mcp(
        home_dir=home,
        project=project,
        plugin_id="plug-a@mkt-a",
        server_name="srv-a",
    )

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            mcp0 = await _send_command(harness, stream, GetMcpStatusCommand(id="mcp-0"))
            rep0 = next(e for e in mcp0 if isinstance(e, RpcMcpStatusReported))
            assert [srv.name for srv in rep0.status.servers] == ["srv-a"]

            # Corrupt user settings before leaving/untrusting the project.
            user_settings = home / ".wisp" / "settings.json"
            user_settings.parent.mkdir(parents=True, exist_ok=True)
            user_settings.write_text("{malformed", encoding="utf-8")

            forget_events = await _send_command(harness, stream, ForgetTrustCommand(id="forget-1"))
            err = next(
                (e for e in forget_events if isinstance(e, ErrorEvent) and "stopped" in e.message),
                None,
            )
            assert err is not None
            mcp_evt = [e for e in forget_events if isinstance(e, McpStatusUpdated)][-1]
            assert mcp_evt.status.servers == ()

            mcp1 = await _send_command(harness, stream, GetMcpStatusCommand(id="mcp-1"))
            rep1 = next(e for e in mcp1 if isinstance(e, RpcMcpStatusReported))
            assert rep1.status.servers == ()
        finally:
            await harness.close()

    anyio.run(scenario)


def test_rpc_add_project_marketplace_resolves_redacted_ssh_url(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    bare = tmp_path / "ssh-market.git"
    work = tmp_path / "ssh-market-work"
    git_env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Wisp Test",
        "GIT_AUTHOR_EMAIL": "wisp@example.com",
        "GIT_COMMITTER_NAME": "Wisp Test",
        "GIT_COMMITTER_EMAIL": "wisp@example.com",
    }
    bare.mkdir()
    subprocess.run(("git", "init", "--bare", "--initial-branch=main"), cwd=bare, check=True)
    subprocess.run(("git", "clone", str(bare), str(work)), cwd=tmp_path, check=True)
    subprocess.run(("git", "checkout", "-b", "main"), cwd=work, check=True)
    _write_json(
        work / ".claude-plugin" / "marketplace.json",
        {"name": "team-ssh", "plugins": [{"name": "helper", "source": "./helper"}]},
    )
    _write_json(
        work / "helper" / ".claude-plugin" / "plugin.json",
        {"name": "helper", "version": "1.0.0"},
    )
    subprocess.run(("git", "add", "."), cwd=work, check=True)
    subprocess.run(("git", "commit", "-m", "init"), cwd=work, env=git_env, check=True)
    subprocess.run(("git", "push", "origin", "main"), cwd=work, env=git_env, check=True)

    ssh_url = "ssh://git@example.com/team/market.git"
    redacted_url = "ssh://<redacted>@example.com/team/market.git"
    project = tmp_path / "project"
    _write_json(
        project / ".wisp" / "settings.json",
        {"extraKnownMarketplaces": {"team-ssh": {"source": {"source": "git", "url": ssh_url}}}},
    )
    record_trust(project, True)

    fetched_urls: list[str] = []

    def _recording_fetch(url: str, *args: object, **kwargs: object) -> object:
        fetched_urls.append(url)
        resolved = bare.as_uri() if url == ssh_url else url
        kwargs["allow_local"] = True
        return real_fetch_git_repo(resolved, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(manager_module, "fetch_git_repo", _recording_fetch)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            init_events = await _send_command(harness, stream, GetPluginsCommand(id="get-1"))
            reported = next(e for e in init_events if isinstance(e, RpcPluginsReported))
            assert [m.source for m in reported.snapshot.pending_marketplaces] == [redacted_url]

            add_events = await _send_command(
                harness,
                stream,
                AddPluginMarketplaceCommand(
                    id="add-ssh",
                    name="team-ssh",
                    source=redacted_url,
                ),
            )
            fin = next(e for e in add_events if isinstance(e, RpcCommandFinished))
            assert fin.ok is True, fin.error
            assert fetched_urls == [ssh_url]
        finally:
            await harness.close()

    anyio.run(scenario)
