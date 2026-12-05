"""Tests for plugin marketplace and lifecycle RPC commands and live skill refresh."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import AsyncIterator, Iterator
from contextlib import contextmanager
from pathlib import Path

import anyio
import pytest
from pydantic import ValidationError

import wisp.plugins.manager as manager_module
from tests.rpc.execution_support import dispatch_parsed
from tests.support.rpc import InProcessRpcHost, build_rpc_executor_fixture
from wisp.config.runtime import WispConfig
from wisp.events import (
    ErrorEvent,
    KnownWispEvent,
    McpStatusUpdated,
    RpcCommandFinished,
    RpcPluginsReported,
    SkillCatalogUpdated,
    SkillInvoked,
    WispEvent,
)
from wisp.plugins.fetch import fetch_git_repo as real_fetch_git_repo
from wisp.providers.events import ProviderResponseCompleted, ProviderResponseStarted
from wisp.providers.fake import ScriptedProvider, _last_user_prompt
from wisp.rpc.commands import (
    AddPluginMarketplaceCommand,
    GetPluginsCommand,
    InstallPluginCommand,
    ParsedRpcCommand,
    PromptCommand,
    RemovePluginMarketplaceCommand,
    RpcCommand,
    RpcCommandAdapter,
    SetPluginEnabledCommand,
    SetPluginMcpServerApprovedCommand,
    UninstallPluginCommand,
    UpdatePluginCommand,
    UpdatePluginMarketplaceCommand,
    detach_secret_fields,
)
from wisp.rpc.coordinator import _RpcControlEvent, _RpcRunningCommand
from wisp.rpc.host import InProcessOptions
from wisp.runtime.extensions import build_runtime


def _git(cwd: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Wisp Test",
        "GIT_AUTHOR_EMAIL": "wisp@example.com",
        "GIT_COMMITTER_NAME": "Wisp Test",
        "GIT_COMMITTER_EMAIL": "wisp@example.com",
    }
    proc = subprocess.run(
        ("git", *args),
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _write_json(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2), encoding="utf-8")


def _init_bare_repo(tmp_path: Path, name: str) -> tuple[Path, Path]:
    bare = tmp_path / f"{name}.git"
    bare.mkdir()
    _git(bare, "init", "--bare", "--initial-branch=main")
    work = tmp_path / f"{name}-work"
    _git(tmp_path, "clone", str(bare), str(work))
    _git(work, "checkout", "-b", "main")
    return bare, work


def _commit_all(work: Path, message: str) -> str:
    _git(work, "add", ".")
    _git(work, "commit", "-m", message)
    sha = _git(work, "rev-parse", "HEAD")
    _git(work, "push", "origin", "main")
    return sha


def _create_marketplace_repo(tmp_path: Path) -> tuple[Path, Path, str]:
    bare, work = _init_bare_repo(tmp_path, "demo-market")
    plugin_dir = work / "plugins" / "demo"
    _write_json(
        work / ".claude-plugin" / "marketplace.json",
        {
            "name": "demo-market",
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {
                    "name": "demo",
                    "source": "./demo",
                    "description": "Demo portable plugin",
                }
            ],
        },
    )
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "demo", "version": "1.0.0", "description": "Demo v1"},
    )
    (plugin_dir / "skills" / "review").mkdir(parents=True)
    (plugin_dir / "skills" / "review" / "SKILL.md").write_text(
        "---\ndescription: Review code\n---\n# Review skill\n",
        encoding="utf-8",
    )
    (plugin_dir / "commands").mkdir()
    (plugin_dir / "commands" / "audit.md").write_text(
        "---\ndescription: Audit crate\nargument-hint: <target>\n---\n"
        "V1_MARKER Root=${CLAUDE_PLUGIN_ROOT} Arg=$ARGUMENTS\n",
        encoding="utf-8",
    )
    _write_json(
        plugin_dir / ".mcp.json",
        {"mcpServers": {"demo-mcp": {"command": "${CLAUDE_PLUGIN_ROOT}/bin/server"}}},
    )
    _write_json(plugin_dir / "hooks" / "hooks.json", {"PreToolUse": []})
    sha = _commit_all(work, "v1")
    return bare, work, sha


def _scripted_provider(count: int) -> ScriptedProvider:
    streams = [
        [
            ProviderResponseStarted(model="scripted"),
            ProviderResponseCompleted(content=f"ok-{idx}", finish_reason="stop"),
        ]
        for idx in range(count)
    ]
    return ScriptedProvider(streams)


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


def test_plugin_rpc_command_models_validate() -> None:
    assert isinstance(RpcCommandAdapter.validate_python({"type": "get_plugins"}), GetPluginsCommand)
    add_cmd = RpcCommandAdapter.validate_python(
        {"type": "add_plugin_marketplace", "source": "owner/repo", "name": "m", "ref": "main"}
    )
    assert isinstance(add_cmd, AddPluginMarketplaceCommand)
    assert add_cmd.ref == "main"
    assert isinstance(
        RpcCommandAdapter.validate_python({"type": "remove_plugin_marketplace", "name": "m"}),
        RemovePluginMarketplaceCommand,
    )
    assert isinstance(
        RpcCommandAdapter.validate_python({"type": "update_plugin_marketplace"}),
        UpdatePluginMarketplaceCommand,
    )
    assert isinstance(
        RpcCommandAdapter.validate_python({"type": "install_plugin", "spec": "demo@m"}),
        InstallPluginCommand,
    )
    assert isinstance(
        RpcCommandAdapter.validate_python(
            {"type": "uninstall_plugin", "spec": "demo@m", "purge_data": True}
        ),
        UninstallPluginCommand,
    )
    assert isinstance(
        RpcCommandAdapter.validate_python(
            {"type": "set_plugin_enabled", "spec": "demo@m", "enabled": False}
        ),
        SetPluginEnabledCommand,
    )
    assert isinstance(
        RpcCommandAdapter.validate_python({"type": "update_plugin"}), UpdatePluginCommand
    )

    with pytest.raises(ValidationError):
        RpcCommandAdapter.validate_python({"type": "install_plugin", "spec": ""})
    with pytest.raises(ValidationError):
        RpcCommandAdapter.validate_python(
            {
                "type": "set_plugin_mcp_server_approved",
                "spec": "demo@m",
                "server_name": "srv",
                "approved": True,
            }
        )
    assert isinstance(
        RpcCommandAdapter.validate_python(
            {
                "type": "set_plugin_mcp_server_approved",
                "spec": "demo@m",
                "server_name": "srv",
                "approved": False,
            }
        ),
        SetPluginMcpServerApprovedCommand,
    )


@pytest.mark.anyio
async def test_rpc_host_plugin_lifecycle_refreshes_catalog_and_expands_commands_live(
    tmp_path: Path,
) -> None:
    bare, work, sha_v1 = _create_marketplace_repo(tmp_path)
    project = tmp_path / "project"
    project.mkdir()
    session_dir = tmp_path / "sessions"
    auth_path = tmp_path / "auth.jsonl"

    provider = _scripted_provider(2)
    runtime = await build_runtime(
        auth_path=auth_path,
        connect_mcp=False,
    )
    runtime.providers.register(provider)
    config = WispConfig(provider="scripted", session_dir=session_dir, auth_path=auth_path)
    harness = await InProcessRpcHost.start(
        config,
        runtime=runtime,
        options=InProcessOptions(
            startup_trusted=True,
            project_context_root=project,
            cwd=project,
        ),
    )
    stream = harness.events()

    try:
        # 1. Initial get_plugins reports empty registries.
        events = await _send_command(harness, stream, GetPluginsCommand(id="p-list-0"))
        reported = next(e for e in events if isinstance(e, RpcPluginsReported))
        assert reported.snapshot.marketplaces == ()
        assert reported.snapshot.plugins == ()

        # 2. Before install, unknown /demo:audit fails closed before calling the provider.
        events = await _send_command(
            harness, stream, PromptCommand(id="prompt-0", prompt="/demo:audit pre")
        )
        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is False
        assert finished.error is not None
        assert "Unknown plugin command 'demo:audit'" in finished.error
        assert provider.calls == []
        assert not any(isinstance(e, SkillInvoked) for e in events)

        # 3. Add marketplace.
        events = await _send_command(
            harness,
            stream,
            AddPluginMarketplaceCommand(id="m-add", source=str(bare)),
        )
        assert not any(isinstance(e, SkillCatalogUpdated) for e in events)
        reported = next(e for e in events if isinstance(e, RpcPluginsReported))
        assert len(reported.snapshot.marketplaces) == 1
        mkt = reported.snapshot.marketplaces[0]
        assert mkt.name == "demo-market"
        assert mkt.plugin_count == 1
        assert len(mkt.plugins) == 1
        assert mkt.plugins[0].name == "demo"
        assert mkt.commit_sha == sha_v1

        # 4. Install plugin -> emits SkillCatalogUpdated + RpcPluginsReported.
        events = await _send_command(
            harness, stream, InstallPluginCommand(id="p-inst", spec="demo@demo-market")
        )
        updated_catalog = next(e for e in events if isinstance(e, SkillCatalogUpdated))
        assert any(cmd.name == "demo:audit" for cmd in updated_catalog.catalog.commands)
        assert any(entry.name == "demo:review" for entry in updated_catalog.catalog.entries)
        reported = next(e for e in events if isinstance(e, RpcPluginsReported))
        plugin = reported.snapshot.plugins[0]
        assert plugin.plugin_id == "demo@demo-market"
        assert plugin.enabled is True
        assert plugin.skill_names == ("skills/review",)
        assert plugin.command_names == ("commands/audit.md",)
        assert plugin.mcp_server_names == ("demo-mcp",)
        assert plugin.unsupported_hooks == ("hooks/hooks.json",)
        assert any(d.code == "unsupported-hooks" for d in plugin.diagnostics)

        events = await _send_command(
            harness, stream, PromptCommand(id="prompt-1", prompt="/demo:audit my-crate")
        )
        invoked = next(e for e in events if isinstance(e, SkillInvoked))
        assert invoked.invocation.name == "demo:audit"
        assert "V1_MARKER" in _last_user_prompt(provider.calls[-1].messages)
        assert "Arg=my-crate" in _last_user_prompt(provider.calls[-1].messages)
        assert "cache/demo-market/demo" in _last_user_prompt(provider.calls[-1].messages)

        # 5. Disable plugin -> SkillCatalogUpdated removes command; prompt fails closed.
        events = await _send_command(
            harness,
            stream,
            SetPluginEnabledCommand(id="p-dis", spec="demo@demo-market", enabled=False),
        )
        updated_catalog = next(e for e in events if isinstance(e, SkillCatalogUpdated))
        assert updated_catalog.catalog.commands == ()
        events = await _send_command(
            harness, stream, PromptCommand(id="prompt-2", prompt="/demo:audit disabled")
        )
        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is False
        assert finished.error is not None
        assert "Unknown plugin command 'demo:audit'" in finished.error
        assert len(provider.calls) == 1
        assert not any(isinstance(e, SkillInvoked) for e in events)

        # Re-enable plugin -> command works again.
        events = await _send_command(
            harness,
            stream,
            SetPluginEnabledCommand(id="p-en", spec="demo@demo-market", enabled=True),
        )
        updated_catalog = next(e for e in events if isinstance(e, SkillCatalogUpdated))
        assert any(cmd.name == "demo:audit" for cmd in updated_catalog.catalog.commands)

        # 6. Push v2 command and run update_plugin_marketplace + update_plugin.
        (work / "plugins" / "demo" / "commands" / "audit.md").write_text(
            "V2_MARKER Arg=$ARGUMENTS\n",
            encoding="utf-8",
        )
        sha_v2 = _commit_all(work, "v2")
        events = await _send_command(
            harness, stream, UpdatePluginMarketplaceCommand(id="m-upd", name=None)
        )
        reported = next(e for e in events if isinstance(e, RpcPluginsReported))
        assert reported.snapshot.marketplaces[0].commit_sha == sha_v2

        events = await _send_command(harness, stream, UpdatePluginCommand(id="p-upd", spec=None))
        assert any(isinstance(e, SkillCatalogUpdated) for e in events)
        reported = next(e for e in events if isinstance(e, RpcPluginsReported))
        assert reported.snapshot.plugins[0].commit_sha == sha_v2

        events = await _send_command(
            harness, stream, PromptCommand(id="prompt-3", prompt="/demo:audit check-v2")
        )
        assert "V2_MARKER Arg=check-v2" in _last_user_prompt(provider.calls[-1].messages)

        # 7. Removing marketplace without --force while plugin is installed fails.
        events = await _send_command(
            harness,
            stream,
            RemovePluginMarketplaceCommand(id="m-rm-fail", name="demo-market", force=False),
        )
        assert any(isinstance(e, ErrorEvent) for e in events)
        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is False

        # Removing marketplace with force=True succeeds, and uninstall cleans data.
        events = await _send_command(
            harness,
            stream,
            RemovePluginMarketplaceCommand(id="m-rm-force", name="demo-market", force=True),
        )
        reported = next(e for e in events if isinstance(e, RpcPluginsReported))
        assert reported.snapshot.marketplaces == ()

        data_marker = Path.home() / ".wisp" / "plugins" / "data" / "demo@demo-market" / "state.txt"
        data_marker.write_text("keep", encoding="utf-8")
        events = await _send_command(
            harness,
            stream,
            UninstallPluginCommand(id="p-uninst", spec="demo@demo-market", purge_data=True),
        )
        updated_catalog = next(e for e in events if isinstance(e, SkillCatalogUpdated))
        assert updated_catalog.catalog.commands == ()
        assert not data_marker.exists()
    finally:
        await harness.close()


@pytest.mark.anyio
async def test_rpc_get_plugins_redacts_url_credentials_and_mutations_reject_while_busy(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    bare, _work, _sha = _create_marketplace_repo(tmp_path)

    @contextmanager
    def _fake_fetch(
        url: str,
        *,
        ref: str | None = None,
        timeout: float = 60.0,
        allow_local: bool = False,
    ) -> Iterator[tuple[Path, str]]:
        assert "secret-token" in url
        assert allow_local is False
        with real_fetch_git_repo(bare.as_uri(), ref=ref, timeout=timeout, allow_local=True) as res:
            yield res

    monkeypatch.setattr(manager_module, "fetch_git_repo", _fake_fetch)

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send)
        executor.plugins_root = plugins_root

        # Secret credentials in source URL are redacted in rpc.plugins snapshot.
        await dispatch_parsed(
            executor,
            {
                "type": "add_plugin_marketplace",
                "id": "add-secret",
                "source": "https://oauth2:secret-token@example.com/demo-market.git",
            },
        )
        completed = await receive.receive()
        assert completed.ok is True
        reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
        assert "secret-token" not in reported.snapshot.marketplaces[0].source
        assert (
            reported.snapshot.marketplaces[0].source
            == "https://<redacted>@example.com/demo-market.git"
        )

        # Mutation while another command is running fails cleanly without spawning a worker.
        running = _RpcRunningCommand(
            command_id="active-1",
            command_type="prompt",
            cancel_scope=anyio.CancelScope(),
        )
        result = await executor.dispatch_parsed(
            ParsedRpcCommand.from_known(
                InstallPluginCommand(id="busy-inst", spec="demo@demo-market")
            ),
            running,
        )
        assert result.running_command is running
        finished = [
            e
            for e in fixture.events
            if isinstance(e, RpcCommandFinished) and e.command_id == "busy-inst"
        ][-1]
        assert finished.ok is False
        assert finished.error is not None
        assert "after the current operation finishes" in finished.error

    await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_add_plugin_marketplace_redacts_credentials_in_errors_repr_and_validation(
    tmp_path: Path,
) -> None:
    secret_url = "file://oauth2:secret-token@evil.example/repo"
    command = AddPluginMarketplaceCommand(id="add-sec", source=secret_url)
    assert "secret-token" not in repr(command)
    assert "secret-token" not in str(command)

    detached = detach_secret_fields(command.model_dump(exclude_none=True))
    assert "secret-token" not in repr(detached)

    bad_payload = json.dumps({"type": "add_plugin_marketplace", "source": secret_url, "name": ""})
    with pytest.raises(ValidationError) as exc_info:
        RpcCommandAdapter.validate_json(bad_payload)
    assert "secret-token" not in str(exc_info.value)
    assert "secret-token" not in exc_info.value.json()

    fixture = await build_rpc_executor_fixture(tmp_path)
    fixture.events.clear()
    send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send)
        executor.plugins_root = tmp_path / "custom-plugins"

        await dispatch_parsed(
            executor,
            {"type": "add_plugin_marketplace", "id": "add-bad-file", "source": secret_url},
        )
        completed = await receive.receive()
        assert completed.ok is False

        finished = [
            e
            for e in fixture.events
            if isinstance(e, RpcCommandFinished) and e.command_id == "add-bad-file"
        ][-1]
        assert finished.ok is False
        assert finished.error is not None
        assert "secret-token" not in finished.error
        assert "<redacted>@" in finished.error

        errors = [e for e in fixture.events if isinstance(e, ErrorEvent)]
        assert errors
        assert all("secret-token" not in e.message for e in errors)
        assert "<redacted>@" in errors[-1].message

    await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_plugin_mutation_honors_precancel_and_midbatch_cancel(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []

    fixture = await build_rpc_executor_fixture(tmp_path)
    fixture.events.clear()
    send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)

    monkeypatch.setattr(
        manager_module.PluginManager, "update_marketplace", lambda _self, name: calls.append(name)
    )

    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send)
        executor.plugins_root = tmp_path / "custom-plugins"

        # Pre-cancelled before worker runs: mutation never executes, no snapshot emitted.
        result = await executor.dispatch_parsed(
            ParsedRpcCommand.from_known(
                UpdatePluginMarketplaceCommand(id="mp-pre", name="market-a")
            ),
            None,
        )
        assert result.running_command is not None
        result.running_command.cancel_scope.cancel()

        completed = await receive.receive()
        assert completed.command_id == "mp-pre"
        assert completed.ok is False
        assert calls == []
        finished = [
            e
            for e in fixture.events
            if isinstance(e, RpcCommandFinished) and e.command_id == "mp-pre"
        ][-1]
        assert finished.ok is False
        assert finished.error == "RPC command cancelled: mp-pre"
        assert not [
            e
            for e in fixture.events
            if isinstance(e, RpcPluginsReported) and e.command_id == "mp-pre"
        ]

    # Mid-batch cancel across 2 marketplaces stops after first and still reports snapshot.
    (tmp_path / "a").mkdir()
    (tmp_path / "b").mkdir()
    bare_a, _work_a, _sha_a = _create_marketplace_repo(tmp_path / "a")
    bare_b, _work_b, _sha_b = _create_marketplace_repo(tmp_path / "b")
    manager = manager_module.PluginManager(plugins_root=tmp_path / "custom-plugins")
    manager.add_marketplace(bare_a.as_uri(), name="market-a")
    manager.add_marketplace(bare_b.as_uri(), name="market-b")

    active_scope: anyio.CancelScope | None = None

    def _update_and_cancel(_self: object, name: str) -> None:
        calls.append(name)
        assert active_scope is not None
        anyio.from_thread.run_sync(active_scope.cancel)

    monkeypatch.setattr(manager_module.PluginManager, "update_marketplace", _update_and_cancel)
    fixture.events.clear()
    send2, receive2 = anyio.create_memory_object_stream[_RpcControlEvent](8)
    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send2)
        executor.plugins_root = tmp_path / "custom-plugins"
        result = await executor.dispatch_parsed(
            ParsedRpcCommand.from_known(UpdatePluginMarketplaceCommand(id="mp-batch", name=None)),
            None,
        )
        assert result.running_command is not None
        active_scope = result.running_command.cancel_scope
        completed = await receive2.receive()
        assert completed.command_id == "mp-batch"
        assert completed.ok is False

    assert calls == ["market-a"]
    reported = [
        e
        for e in fixture.events
        if isinstance(e, RpcPluginsReported) and e.command_id == "mp-batch"
    ]
    assert len(reported) == 1
    finished = [
        e
        for e in fixture.events
        if isinstance(e, RpcCommandFinished) and e.command_id == "mp-batch"
    ][-1]
    assert finished.ok is False
    assert finished.error == "RPC command cancelled: mp-batch"

    # Outer TaskGroup cancellation skips remaining items and does not write RpcCommandFinished.
    calls.clear()
    fixture.events.clear()
    entered = anyio.Event()
    send3, _receive3 = anyio.create_memory_object_stream[_RpcControlEvent](8)

    async def _run_and_cancel_outer() -> None:
        async with anyio.create_task_group() as outer_tg:

            def _slow_update(_self: object, name: str) -> None:
                calls.append(name)
                anyio.from_thread.run_sync(entered.set)
                anyio.from_thread.run_sync(outer_tg.cancel_scope.cancel)

            monkeypatch.setattr(manager_module.PluginManager, "update_marketplace", _slow_update)
            executor = fixture.executor(task_group=outer_tg, send=send3)
            executor.plugins_root = tmp_path / "custom-plugins"
            await executor.dispatch_parsed(
                ParsedRpcCommand.from_known(
                    UpdatePluginMarketplaceCommand(id="mp-outer", name=None)
                ),
                None,
            )
            await entered.wait()

    await _run_and_cancel_outer()
    assert calls == ["market-a"]
    assert not [
        e
        for e in fixture.events
        if isinstance(e, RpcCommandFinished) and e.command_id == "mp-outer"
    ]

    await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_add_marketplace_resolves_relative_source_against_session_cwd(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proc_dir = tmp_path / "proc"
    session_dir = tmp_path / "session"
    proc_market = proc_dir / "local-market"
    session_market = session_dir / "local-market"
    _write_json(
        proc_market / ".claude-plugin" / "marketplace.json",
        {"name": "proc-market", "plugins": []},
    )
    _write_json(
        session_market / ".claude-plugin" / "marketplace.json",
        {"name": "session-market", "plugins": []},
    )
    monkeypatch.chdir(proc_dir)

    fixture = await build_rpc_executor_fixture(tmp_path)
    fixture.agent.move_into(session_dir)
    fixture.events.clear()
    send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send)
        executor.plugins_root = tmp_path / "custom-plugins"

        await dispatch_parsed(
            executor,
            {"type": "add_plugin_marketplace", "id": "add-rel", "source": "./local-market"},
        )
        completed = await receive.receive()
        assert completed.ok is True

    reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
    assert [m.name for m in reported.snapshot.marketplaces] == ["session-market"]
    await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_partial_uninstall_failure_reconciles_live_catalog_and_snapshot(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    bare, _work, _sha = _create_marketplace_repo(tmp_path)

    fixture = await build_rpc_executor_fixture(tmp_path)
    fixture.events.clear()
    send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send)
        executor.plugins_root = tmp_path / "custom-plugins"

        await dispatch_parsed(
            executor,
            {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
        )
        assert (await receive.receive()).ok is True

        await dispatch_parsed(
            executor,
            {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
        )
        assert (await receive.receive()).ok is True
        assert any(
            c.name == "demo:audit" for c in fixture.agent.configuration.skill_catalog.commands
        )

        fixture.events.clear()

        def _fail_cleanup(_self: object, _target: Path, *, root: Path) -> None:
            del root
            raise OSError("permission denied")

        monkeypatch.setattr(manager_module.PluginManager, "_remove_dir_within", _fail_cleanup)
        await dispatch_parsed(
            executor,
            {"type": "uninstall_plugin", "id": "uninst-1", "spec": "demo@demo-market"},
        )
        completed = await receive.receive()
        assert completed.command_id == "uninst-1"
        assert completed.ok is False

    finished = [
        e
        for e in fixture.events
        if isinstance(e, RpcCommandFinished) and e.command_id == "uninst-1"
    ][-1]
    assert finished.ok is False
    assert any(isinstance(e, SkillCatalogUpdated) for e in fixture.events)
    assert not any(
        c.name == "demo:audit" for c in fixture.agent.configuration.skill_catalog.commands
    )
    reported = [
        e
        for e in fixture.events
        if isinstance(e, RpcPluginsReported) and e.command_id == "uninst-1"
    ]
    assert len(reported) == 1
    assert reported[0].snapshot.plugins == ()
    await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_rpc_plugin_mcp_confirmation_restarts_runtime_and_update_revokes(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import wisp.rpc.handlers.mcp as rpc_mcp_module
    from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection
    from wisp.rpc.host import RpcToolApprovalPolicy
    from wisp.tools.approval import ToolApprovalPolicy

    bare, work, _sha = _create_marketplace_repo(tmp_path)
    plugin_dir = work / "plugins" / "demo"
    _write_json(
        plugin_dir / ".mcp.json",
        {
            "mcpServers": {
                "plugin-mcp": {
                    "command": "${CLAUDE_PLUGIN_ROOT}/bin/srv",
                    "args": ["--data", "${CLAUDE_PLUGIN_DATA}"],
                    "env": {"PLUGIN_SECRET": "top-secret-rpc-val"},
                }
            }
        },
    )
    _commit_all(work, "add plugin mcp v1")

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    home_dir = tmp_path / "rpc-home"
    home_dir.mkdir()

    observed_restarts: list[tuple[str, ...]] = []

    async def _fake_restart_mcp_servers(runtime: object, servers: tuple[object, ...]) -> None:
        del runtime
        observed_restarts.append(tuple(s.name for s in servers))

    monkeypatch.setattr(rpc_mcp_module, "restart_mcp_servers", _fake_restart_mcp_servers)

    approvals = RpcToolApprovalPolicy(ToolApprovalPolicy.require_approval())
    tool_selection = RpcToolSelection(all_tools=True, allow_read_tools=False, allowed_tools=())
    mcp_servers = RpcMcpServers(
        runtime=fixture.runtime,
        agent=fixture.agent,
        tool_selection=tool_selection,
        revoke_session_tool_grants=approvals.revoke_session_tool_grants,
        home_dir=home_dir,
        plugins_root=plugins_root,
    )

    fixture.events.clear()
    send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
    async with anyio.create_task_group() as task_group:
        executor = fixture.executor(task_group=task_group, send=send)
        executor.plugins_home_dir = home_dir
        executor.plugins_root = plugins_root
        executor.mcp_servers = mcp_servers

        await dispatch_parsed(
            executor,
            {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
        )
        assert (await receive.receive()).ok is True

        # Install keeps bundled MCP server unapproved and triggers no restart.
        await dispatch_parsed(
            executor,
            {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
        )
        assert (await receive.receive()).ok is True
        assert observed_restarts == []

        reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
        plugin_summary = reported.snapshot.plugins[0]
        assert len(plugin_summary.mcp_servers) == 1
        mcp_entry = plugin_summary.mcp_servers[0]
        assert mcp_entry.name == "plugin-mcp"
        assert mcp_entry.approved is False
        assert mcp_entry.launch is not None
        assert mcp_entry.launch.env_names == ("PLUGIN_SECRET",)
        assert "top-secret-rpc-val" not in json.dumps(reported.model_dump(mode="json"))

        # Mismatched expected launch fails closed without restarting.
        await dispatch_parsed(
            executor,
            {
                "type": "set_plugin_mcp_server_approved",
                "id": "app-bad",
                "spec": "demo@demo-market",
                "server_name": "plugin-mcp",
                "approved": True,
                "expected": {"command": "/wrong/cmd", "args": [], "env_names": [], "env_from": []},
            },
        )
        assert (await receive.receive()).ok is False
        assert observed_restarts == []

        # Matching expected launch approves, restarts MCP servers, and emits McpStatusUpdated.
        await dispatch_parsed(
            executor,
            {
                "type": "set_plugin_mcp_server_approved",
                "id": "app-ok",
                "spec": "demo@demo-market",
                "server_name": "plugin-mcp",
                "approved": True,
                "expected": mcp_entry.launch.model_dump(mode="json"),
            },
        )
        assert (await receive.receive()).ok is True
        assert observed_restarts == [("plugin-mcp",)]
        assert any(isinstance(e, McpStatusUpdated) for e in fixture.events)

        reported_after_app = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
        assert reported_after_app.snapshot.plugins[0].mcp_servers[0].approved is True

        # Disable stops the approved plugin MCP server live.
        await dispatch_parsed(
            executor,
            {
                "type": "set_plugin_enabled",
                "id": "dis-1",
                "spec": "demo@demo-market",
                "enabled": False,
            },
        )
        assert (await receive.receive()).ok is True
        assert observed_restarts[-1] == ()

        # Re-enable brings it back live (approval was preserved).
        await dispatch_parsed(
            executor,
            {
                "type": "set_plugin_enabled",
                "id": "en-1",
                "spec": "demo@demo-market",
                "enabled": True,
            },
        )
        assert (await receive.receive()).ok is True
        assert observed_restarts[-1] == ("plugin-mcp",)

        # Update plugin with changed command revokes approval and stops server live.
        _write_json(
            plugin_dir / ".mcp.json",
            {
                "mcpServers": {
                    "plugin-mcp": {
                        "command": "/new/cmd",
                        "args": [],
                    }
                }
            },
        )
        _commit_all(work, "change mcp command")
        await dispatch_parsed(
            executor,
            {"type": "update_plugin_marketplace", "id": "up-mkt", "name": "demo-market"},
        )
        assert (await receive.receive()).ok is True
        await dispatch_parsed(
            executor,
            {"type": "update_plugin", "id": "up-plg", "spec": "demo@demo-market"},
        )
        assert (await receive.receive()).ok is True
        assert observed_restarts[-1] == ()
        reported_after_upd = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
        assert reported_after_upd.snapshot.plugins[0].mcp_servers[0].approved is False

    await fixture.runtime.aclose()


@pytest.mark.process
@pytest.mark.anyio
async def test_rpc_plugin_mcp_real_stdio_server_starts_only_after_approval(
    tmp_path: Path,
) -> None:
    import sys

    from tests.support.paths import FIXTURES_DIR
    from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection
    from wisp.rpc.host import RpcToolApprovalPolicy
    from wisp.tools.approval import ToolApprovalPolicy

    bare, work, _sha = _create_marketplace_repo(tmp_path)
    plugin_dir = work / "plugins" / "demo"
    _write_json(
        plugin_dir / ".mcp.json",
        {
            "mcpServers": {
                "fixture": {
                    "command": sys.executable,
                    "args": ["-u", str(FIXTURES_DIR / "mcp_stdio_server.py")],
                    "env": {
                        "PLUGIN_ROOT_ENV": "${CLAUDE_PLUGIN_ROOT}",
                        "PLUGIN_DATA_ENV": "${CLAUDE_PLUGIN_DATA}",
                    },
                }
            }
        },
    )
    _commit_all(work, "add real fixture stdio mcp")

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    home_dir = tmp_path / "rpc-home"
    home_dir.mkdir()
    approvals = RpcToolApprovalPolicy(ToolApprovalPolicy.require_approval())
    mcp_servers = RpcMcpServers(
        runtime=fixture.runtime,
        agent=fixture.agent,
        tool_selection=RpcToolSelection(all_tools=True, allow_read_tools=False, allowed_tools=()),
        revoke_session_tool_grants=approvals.revoke_session_tool_grants,
        home_dir=home_dir,
        plugins_root=plugins_root,
    )

    try:
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
        async with anyio.create_task_group() as task_group:
            executor = fixture.executor(task_group=task_group, send=send)
            executor.plugins_home_dir = home_dir
            executor.plugins_root = plugins_root
            executor.mcp_servers = mcp_servers

            await dispatch_parsed(
                executor,
                {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
            )
            assert (await receive.receive()).ok is True
            await dispatch_parsed(
                executor,
                {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
            )
            assert (await receive.receive()).ok is True
            assert not any(t.name.startswith("mcp__fixture__") for t in fixture.agent.tools)

            reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
            launch = reported.snapshot.plugins[0].mcp_servers[0].launch
            assert launch is not None

            await dispatch_parsed(
                executor,
                {
                    "type": "set_plugin_mcp_server_approved",
                    "id": "app-1",
                    "spec": "demo@demo-market",
                    "server_name": "fixture",
                    "approved": True,
                    "expected": launch.model_dump(mode="json"),
                },
            )
            assert (await receive.receive()).ok is True
            assert any(t.name == "mcp__fixture__echo" for t in fixture.agent.tools)

            await dispatch_parsed(
                executor,
                {
                    "type": "set_plugin_mcp_server_approved",
                    "id": "rev-1",
                    "spec": "demo@demo-market",
                    "server_name": "fixture",
                    "approved": False,
                },
            )
            assert (await receive.receive()).ok is True
            assert not any(t.name.startswith("mcp__fixture__") for t in fixture.agent.tools)
    finally:
        await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_apply_project_does_not_load_or_spawn_plugin_mcp_servers(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import wisp.rpc.host as host_module
    from wisp.config.mcp_servers import add_user_mcp_servers
    from wisp.mcp.config import McpServerConfig
    from wisp.plugins.manager import PluginManager
    from wisp.plugins.mcp import discover_installed_plugin_mcp_servers, load_effective_mcp_servers
    from wisp.rpc.configuration import (
        RpcProjectConfiguration,
        _ConfigOverrides,
        _RpcConfigureOverrides,
    )
    from wisp.runtime.extensions import build_runtime

    home = Path.home()
    bare, work, _sha = _create_marketplace_repo(tmp_path)
    _write_json(
        work / "plugins" / "demo" / ".mcp.json",
        {
            "mcpServers": {
                "plugin-only": {"command": "/bin/echo", "args": ["plugin"]},
                "shared-name": {"command": "/bin/echo", "args": ["from-plugin"]},
            }
        },
    )
    _commit_all(work, "add plugin mcp servers")

    manager = PluginManager(home_dir=home)
    manager.add_marketplace(bare.as_uri(), name="demo-market")
    record = manager.install_plugin("demo@demo-market")
    specs, _ = discover_installed_plugin_mcp_servers(record)
    for spec in specs:
        manager.approve_plugin_mcp_server(
            "demo@demo-market",
            spec.server_name,
            expected=spec.launch,
        )
    add_user_mcp_servers(
        (McpServerConfig(name="shared-name", url="https://user.example/mcp"),),
        home_dir=home,
    )
    assert len(load_effective_mcp_servers(home_dir=home, user_servers=())) == 2

    startup_root = tmp_path / "proj-a"
    next_root = tmp_path / "proj-b"
    startup_root.mkdir()
    _write_json(next_root / ".wisp" / "settings.json", {"model": "project-model"})
    overrides = _ConfigOverrides(
        provider="fake",
        session_dir=tmp_path / "sessions",
        auth_path=tmp_path / "auth.json",
    )
    startup_cfg = overrides.build(trusted=False, project_dir=startup_root)
    live_runtime = await build_runtime(auth_path=startup_cfg.auth_path, connect_mcp=False)
    config_proj = RpcProjectConfiguration(
        startup_config=startup_cfg,
        startup_trusted=False,
        config_overrides=overrides,
        project_context_root=startup_root,
        runtime_builder=host_module.build_session_runtime,
        configure_overrides=_RpcConfigureOverrides(),
    )

    real_build_runtime = host_module.build_runtime
    seen_mcp_args: list[tuple[object, ...]] = []
    loader_calls: list[object] = []

    async def _recording_build_runtime(**kwargs: object) -> object:
        seen_mcp_args.append(tuple(kwargs.get("mcp_servers", ())))  # type: ignore[arg-type]
        return await real_build_runtime(
            auth_path=kwargs["auth_path"],  # type: ignore[arg-type]
            retry_policy=kwargs["retry_policy"],  # type: ignore[arg-type]
            codex_read_timeout_seconds=kwargs["codex_read_timeout_seconds"],  # type: ignore[arg-type]
            mcp_servers=kwargs["mcp_servers"],  # type: ignore[arg-type]
            openai_compatible=kwargs["openai_compatible"],  # type: ignore[arg-type]
            anthropic_cache_ttl=kwargs["anthropic_cache_ttl"],  # type: ignore[arg-type]
            connect_mcp=bool(kwargs["connect_mcp"]),
        )

    def _fail_loader(**kwargs: object) -> tuple[object, ...]:
        loader_calls.append(kwargs)
        raise AssertionError("apply_project must not load plugin MCP servers")

    monkeypatch.setattr(host_module, "build_runtime", _recording_build_runtime)
    monkeypatch.setattr(host_module, "load_effective_mcp_servers", _fail_loader)

    try:
        applied = await config_proj.apply_project(
            root=next_root,
            trusted=True,
            runtime=live_runtime,
            cwd=next_root,
            retained_protected_paths=(),
            commit=lambda _c: None,
        )
        assert applied is not None
        assert loader_calls == []
        assert seen_mcp_args == [()]
    finally:
        await live_runtime.aclose()


@pytest.mark.anyio
async def test_rpc_plugin_mcp_reload_failure_reports_command_error_without_crashing(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import wisp.rpc.handlers.plugins as rpc_plugins_handler
    from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection
    from wisp.rpc.host import RpcToolApprovalPolicy
    from wisp.tools.approval import ToolApprovalPolicy

    bare, work, _sha = _create_marketplace_repo(tmp_path)
    _write_json(
        work / "plugins" / "demo" / ".mcp.json",
        {"mcpServers": {"plugin-mcp": {"url": "https://example.com/mcp"}}},
    )
    _commit_all(work, "add http mcp")

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    home_dir = tmp_path / "rpc-home"
    home_dir.mkdir()
    approvals = RpcToolApprovalPolicy(ToolApprovalPolicy.require_approval())
    mcp_servers = RpcMcpServers(
        runtime=fixture.runtime,
        agent=fixture.agent,
        tool_selection=RpcToolSelection(all_tools=True, allow_read_tools=False, allowed_tools=()),
        revoke_session_tool_grants=approvals.revoke_session_tool_grants,
        home_dir=home_dir,
        plugins_root=plugins_root,
    )

    async def _broken_reload(**_kwargs: object) -> None:
        raise OSError("unexpected mcp restart failure")

    def _broken_snapshot(**_kwargs: object) -> tuple[object, ...]:
        raise OSError("boom reading baseline")

    try:
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
        async with anyio.create_task_group() as task_group:
            executor = fixture.executor(task_group=task_group, send=send)
            executor.plugins_home_dir = home_dir
            executor.plugins_root = plugins_root
            executor.mcp_servers = mcp_servers

            await dispatch_parsed(
                executor,
                {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
            )
            assert (await receive.receive()).ok is True
            await dispatch_parsed(
                executor,
                {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
            )
            assert (await receive.receive()).ok is True

            monkeypatch.setattr(mcp_servers, "reload_active_servers", _broken_reload)
            monkeypatch.setattr(
                rpc_plugins_handler, "load_approved_plugin_mcp_servers", _broken_snapshot
            )

            reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
            launch = reported.snapshot.plugins[0].mcp_servers[0].launch
            assert launch is not None

            await dispatch_parsed(
                executor,
                {
                    "type": "set_plugin_mcp_server_approved",
                    "id": "app-err",
                    "spec": "demo@demo-market",
                    "server_name": "plugin-mcp",
                    "approved": True,
                    "expected": launch.model_dump(mode="json"),
                },
            )
            finished = await receive.receive()
            assert finished.ok is False
            err_events = [
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "app-err"
            ]
            assert len(err_events) == 1
            assert err_events[0].error == "Plugin updated, but reloading MCP servers failed."
    finally:
        await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_rpc_plugin_empty_and_invalid_mcp_keys_produce_valid_snapshot(
    tmp_path: Path,
) -> None:
    bare, work, _sha = _create_marketplace_repo(tmp_path)
    _write_json(
        work / "plugins" / "demo" / ".mcp.json",
        {
            "mcpServers": {
                "": {"command": "/bin/echo"},
                "broken": "not-an-object",
                "valid-http": {"url": "https://example.com/mcp"},
            }
        },
    )
    _commit_all(work, "add empty and invalid mcp keys")

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    home_dir = tmp_path / "rpc-home"
    home_dir.mkdir()
    try:
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
        async with anyio.create_task_group() as task_group:
            executor = fixture.executor(task_group=task_group, send=send)
            executor.plugins_home_dir = home_dir
            executor.plugins_root = plugins_root

            await dispatch_parsed(
                executor,
                {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
            )
            assert (await receive.receive()).ok is True
            await dispatch_parsed(
                executor,
                {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
            )
            assert (await receive.receive()).ok is True
            await dispatch_parsed(executor, {"type": "get_plugins", "id": "get-1"})
            assert (await receive.receive()).ok is True

            reported = [
                e
                for e in fixture.events
                if isinstance(e, RpcPluginsReported) and e.command_id == "get-1"
            ]
            assert len(reported) == 1
            by_name = {entry.name: entry for entry in reported[0].snapshot.plugins[0].mcp_servers}
            assert sorted(by_name) == ["broken", "valid-http"]
            assert by_name["broken"].error is not None
            assert by_name["valid-http"].launch is not None
    finally:
        await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_rpc_plugin_mutation_reconciles_runtime_drift_after_external_tamper(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import wisp.rpc.handlers.mcp as rpc_mcp_module
    from wisp.mcp.config import McpServerConfig
    from wisp.plugins.manager import PluginManager
    from wisp.plugins.mcp import load_approved_plugin_mcp_servers
    from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection
    from wisp.rpc.host import RpcToolApprovalPolicy
    from wisp.tools.approval import ToolApprovalPolicy

    bare, work, _sha = _create_marketplace_repo(tmp_path)
    _write_json(
        work / "plugins" / "demo" / ".mcp.json",
        {"mcpServers": {"plugin-mcp": {"url": "https://example.com/mcp"}}},
    )
    _commit_all(work, "add http mcp")

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    home_dir = tmp_path / "rpc-home"
    home_dir.mkdir()
    observed_restarts: list[tuple[str, ...]] = []

    async def _fake_restart_mcp_servers(
        runtime: object,
        servers: tuple[McpServerConfig, ...],
    ) -> None:
        observed_restarts.append(tuple(s.name for s in servers))
        fixture.runtime.replace_mcp_state(
            None,
            mcp_server_configs=servers,
            disabled_mcp_servers=(),
            failed_mcp_servers=(),
            unavailable_tool_prefixes=(),
        )

    monkeypatch.setattr(rpc_mcp_module, "restart_mcp_servers", _fake_restart_mcp_servers)
    approvals = RpcToolApprovalPolicy(ToolApprovalPolicy.require_approval())
    mcp_servers = RpcMcpServers(
        runtime=fixture.runtime,
        agent=fixture.agent,
        tool_selection=RpcToolSelection(all_tools=True, allow_read_tools=False, allowed_tools=()),
        revoke_session_tool_grants=approvals.revoke_session_tool_grants,
        home_dir=home_dir,
        plugins_root=plugins_root,
    )

    try:
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
        async with anyio.create_task_group() as task_group:
            executor = fixture.executor(task_group=task_group, send=send)
            executor.plugins_home_dir = home_dir
            executor.plugins_root = plugins_root
            executor.mcp_servers = mcp_servers

            await dispatch_parsed(
                executor,
                {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
            )
            assert (await receive.receive()).ok is True
            await dispatch_parsed(
                executor,
                {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
            )
            assert (await receive.receive()).ok is True

            reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
            launch = reported.snapshot.plugins[0].mcp_servers[0].launch
            assert launch is not None
            await dispatch_parsed(
                executor,
                {
                    "type": "set_plugin_mcp_server_approved",
                    "id": "app-1",
                    "spec": "demo@demo-market",
                    "server_name": "plugin-mcp",
                    "approved": True,
                    "expected": launch.model_dump(mode="json"),
                },
            )
            assert (await receive.receive()).ok is True
            assert [s.name for s in fixture.runtime.mcp_server_configs] == ["plugin-mcp"]

            # Simulate external deletion of the cached `.mcp.json` while the server is running.
            installed = PluginManager(
                home_dir=home_dir, plugins_root=plugins_root
            ).get_installed_plugin("demo@demo-market")
            install_path = Path(installed.cache_path)
            (install_path / ".mcp.json").unlink()
            assert (
                load_approved_plugin_mcp_servers(home_dir=home_dir, plugins_root=plugins_root) == ()
            )

            observed_restarts.clear()
            await dispatch_parsed(
                executor,
                {
                    "type": "set_plugin_enabled",
                    "id": "dis-1",
                    "spec": "demo@demo-market",
                    "enabled": False,
                },
            )
            assert (await receive.receive()).ok is True
            assert observed_restarts == [()]
            assert fixture.runtime.mcp_server_configs == ()
    finally:
        await fixture.runtime.aclose()


@pytest.mark.anyio
async def test_rpc_mcp_management_handles_plugin_owned_servers(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import wisp.rpc.handlers.mcp as rpc_mcp_module
    from wisp.mcp.config import McpServerConfig
    from wisp.plugins.manager import PluginManager
    from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection
    from wisp.rpc.host import RpcToolApprovalPolicy
    from wisp.tools.approval import ToolApprovalPolicy

    bare, work, _sha = _create_marketplace_repo(tmp_path)
    _write_json(
        work / "plugins" / "demo" / ".mcp.json",
        {"mcpServers": {"plugin-mcp": {"url": "https://example.com/mcp"}}},
    )
    _commit_all(work, "add http mcp")

    fixture = await build_rpc_executor_fixture(tmp_path)
    plugins_root = tmp_path / "custom-plugins"
    home_dir = tmp_path / "rpc-home"
    home_dir.mkdir()
    observed_restarts: list[tuple[str, ...]] = []

    async def _fake_restart_mcp_servers(
        runtime: object,
        servers: tuple[McpServerConfig, ...],
    ) -> None:
        observed_restarts.append(tuple(s.name for s in servers))
        fixture.runtime.replace_mcp_state(
            None,
            mcp_server_configs=servers,
            disabled_mcp_servers=(),
            failed_mcp_servers=(),
            unavailable_tool_prefixes=(),
        )

    monkeypatch.setattr(rpc_mcp_module, "restart_mcp_servers", _fake_restart_mcp_servers)
    approvals = RpcToolApprovalPolicy(ToolApprovalPolicy.require_approval())
    mcp_servers = RpcMcpServers(
        runtime=fixture.runtime,
        agent=fixture.agent,
        tool_selection=RpcToolSelection(all_tools=True, allow_read_tools=False, allowed_tools=()),
        revoke_session_tool_grants=approvals.revoke_session_tool_grants,
        home_dir=home_dir,
        plugins_root=plugins_root,
    )

    try:
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](8)
        async with anyio.create_task_group() as task_group:
            executor = fixture.executor(task_group=task_group, send=send)
            executor.plugins_home_dir = home_dir
            executor.plugins_root = plugins_root
            executor.mcp_servers = mcp_servers

            await dispatch_parsed(
                executor,
                {"type": "add_plugin_marketplace", "id": "add-1", "source": bare.as_uri()},
            )
            assert (await receive.receive()).ok is True
            await dispatch_parsed(
                executor,
                {"type": "install_plugin", "id": "inst-1", "spec": "demo@demo-market"},
            )
            assert (await receive.receive()).ok is True

            reported = [e for e in fixture.events if isinstance(e, RpcPluginsReported)][-1]
            launch = reported.snapshot.plugins[0].mcp_servers[0].launch
            assert launch is not None
            await dispatch_parsed(
                executor,
                {
                    "type": "set_plugin_mcp_server_approved",
                    "id": "app-1",
                    "spec": "demo@demo-market",
                    "server_name": "plugin-mcp",
                    "approved": True,
                    "expected": launch.model_dump(mode="json"),
                },
            )
            assert (await receive.receive()).ok is True
            assert [s.name for s in fixture.runtime.mcp_server_configs] == ["plugin-mcp"]

            # Remove returns a clear plugin-ownership error instead of "no MCP server configured".
            await dispatch_parsed(
                executor,
                {"type": "remove_mcp_server", "id": "rm-1", "name": "plugin-mcp"},
            )
            assert (await receive.receive()).ok is False
            rm_err = [
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "rm-1"
            ][0].error
            assert rm_err is not None
            assert "demo@demo-market" in rm_err

            # Enable asks the user to use `/plugin mcp approve`.
            await dispatch_parsed(
                executor,
                {
                    "type": "set_mcp_server_enabled",
                    "id": "en-1",
                    "name": "plugin-mcp",
                    "enabled": True,
                    "expected": launch.model_dump(mode="json"),
                },
            )
            assert (await receive.receive()).ok is False
            en_err = [
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "en-1"
            ][0].error
            assert en_err is not None
            assert "/plugin mcp approve" in en_err

            # Mark read-only explains per-tool overrides are user-configured only.
            await dispatch_parsed(
                executor,
                {
                    "type": "mark_mcp_tools_read_only",
                    "id": "ro-1",
                    "name": "plugin-mcp",
                    "tool_names": ["read"],
                },
            )
            assert (await receive.receive()).ok is False
            ro_err = [
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "ro-1"
            ][0].error
            assert ro_err is not None
            assert "demo@demo-market" in ro_err

            # Disable revokes plugin MCP approval and stops the running server.
            observed_restarts.clear()
            await dispatch_parsed(
                executor,
                {
                    "type": "set_mcp_server_enabled",
                    "id": "dis-1",
                    "name": "plugin-mcp",
                    "enabled": False,
                },
            )
            assert (await receive.receive()).ok is True
            assert observed_restarts == [()]
            assert fixture.runtime.mcp_server_configs == ()
            refreshed = PluginManager(
                home_dir=home_dir, plugins_root=plugins_root
            ).get_installed_plugin("demo@demo-market")
            assert refreshed.approved_mcp_servers == {}
    finally:
        await fixture.runtime.aclose()
