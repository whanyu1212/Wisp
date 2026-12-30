"""Tests for ``get_settings`` and ``update_settings`` RPC commands."""

from __future__ import annotations

import json
from collections.abc import AsyncIterator
from pathlib import Path

import anyio
import pytest
from pytest import MonkeyPatch

from tests.support.rpc import (
    InProcessRpcHost,
    build_rpc_executor_fixture,
    preserve_running_command,
    reject_unexpected_command,
)
from wisp.config.runtime import WispConfig
from wisp.config.settings import user_settings_path
from wisp.events import (
    KnownWispEvent,
    RpcCommandFinished,
    RpcSettingsReported,
    WispEvent,
)
from wisp.rpc.commands import (
    GetSettingsCommand,
    ParsedRpcCommand,
    RpcCommand,
    RpcOpenAICompatibleSettingsInput,
    RpcRetrySettingsInput,
    UpdateSettingsCommand,
)
from wisp.rpc.configuration import RpcProjectConfiguration, _ConfigOverrides
from wisp.rpc.coordinator import _RpcInputCommand, _RpcRunningCommand
from wisp.rpc.handlers.reload import RpcSettingsReloader
from wisp.rpc.handlers.settings import (
    handle_rpc_get_settings_command,
    handle_rpc_update_settings_command,
)
from wisp.rpc.host import InProcessOptions
from wisp.trust.records import record_trust


def _write_json(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload), encoding="utf-8")


async def _send_command(
    harness: InProcessRpcHost,
    stream: AsyncIterator[KnownWispEvent],
    command: RpcCommand,
) -> list[WispEvent]:
    assert command.id is not None
    await harness.send(command)
    events: list[WispEvent] = []
    with anyio.fail_after(10):
        async for event in stream:
            events.append(event)
            if isinstance(event, RpcCommandFinished) and event.command_id == command.id:
                return events
    raise AssertionError(f"Command {command.id} did not finish")


def test_get_settings_redacts_mcp_secrets_and_attributes_overrides(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    project.mkdir()
    _write_json(
        user_settings_path(home_dir=home),
        {
            "provider": "openai",
            "model": "gpt-5",
            "web_search": False,
            "mcp_servers": {
                "github": {
                    "command": "npx",
                    "args": ["-y", "server"],
                    "env": {"GITHUB_TOKEN": "ghp_super_secret_token"},
                },
                "remote": {
                    "url": "https://mcp.example.com",
                    "headers": {"X-Api-Key": "header_secret_value"},
                },
            },
            "tui_keybindings": {"submit": ["enter"]},
        },
    )
    # Trusted project can override provider/model/session_dir/auth_path, never user-only fields.
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "provider": "anthropic",
            "web_search": True,
            "protected_paths": [],
        },
    )
    monkeypatch.setenv("WISP_WEB_SEARCH", "true")

    async def scenario() -> RpcSettingsReported:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            config = WispConfig.from_env(project_dir=project, trusted=True)
            proj_cfg = RpcProjectConfiguration(
                startup_config=config,
                startup_trusted=True,
                config_overrides=_ConfigOverrides(model="cli-model"),
                project_context_root=project,
                runtime_builder=lambda _cfg: anyio.sleep(0),  # type: ignore[arg-type, return-value]
            )
            fixture.configure_overrides.effort = "high"
            fixture.configure_overrides.has_effort = True
            await handle_rpc_get_settings_command(
                GetSettingsCommand(id="get-1"),
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                home_dir=home,
            )
            finished = next(e for e in fixture.events if isinstance(e, RpcCommandFinished))
            assert finished.ok is True, finished.error
            return next(e for e in fixture.events if isinstance(e, RpcSettingsReported))
        finally:
            await fixture.runtime.aclose()

    report = anyio.run(scenario)
    serialized = report.model_dump_json()
    assert "ghp_super_secret_token" not in serialized
    assert "header_secret_value" not in serialized
    assert report.settings.user.provider == "openai"
    assert [srv.name for srv in report.settings.user.mcp_servers] == ["github", "remote"]
    assert report.settings.user.mcp_servers[0].launch.env_names == ("GITHUB_TOKEN",)
    assert report.settings.user.mcp_servers[1].launch.header_names == ("X-Api-Key",)
    assert "protected_paths" in report.settings.user_only_fields
    assert "web_search" in report.settings.user_only_fields

    overrides = {item.field: item.source for item in report.settings.overrides}
    assert overrides["provider"] == "project"
    assert overrides["model"] == "cli"
    assert overrides["web_search"] == "env"
    assert overrides["effort"] == "session"


def test_get_settings_fails_cleanly_on_corrupt_user_file_and_bypasses_active_prompt(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    corrupt_path = user_settings_path(home_dir=home)
    corrupt_path.parent.mkdir(parents=True, exist_ok=True)
    corrupt_path.write_text('{"mcp_servers":{"s":{"env":{"SECRET":"leak_me"}}', encoding="utf-8")

    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            await handle_rpc_get_settings_command(
                GetSettingsCommand(id="get-corrupt"),
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                home_dir=home,
            )
            finished = next(e for e in fixture.events if isinstance(e, RpcCommandFinished))
            assert finished.ok is False
            assert finished.error is not None
            assert "leak_me" not in finished.error

            # Also verify coordinator allows get_settings during an active prompt.
            fixture.coordinator.running_command = _RpcRunningCommand(
                command_id="prompt-1",
                command_type="prompt",
                cancel_scope=anyio.CancelScope(),
            )
            dispatched: list[str] = []

            async def dispatch(command: ParsedRpcCommand, running: _RpcRunningCommand | None):
                dispatched.append(command.command_type)
                return await preserve_running_command(command, running)

            await fixture.coordinator.handle_event(
                _RpcInputCommand(
                    command=ParsedRpcCommand.from_known(GetSettingsCommand(id="get-bypass"))
                ),
                dispatch=dispatch,
                reject=reject_unexpected_command,
            )
            assert dispatched == ["get_settings"]
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)


def test_update_settings_persists_live_reloads_and_preserves_readonly_fields(
    tmp_path: Path,
) -> None:
    home = tmp_path / "custom_home"
    project = tmp_path / "project"
    project.mkdir()
    settings_file = user_settings_path(home_dir=home)
    _write_json(
        settings_file,
        {
            "provider": "fake",
            "effort": "high",
            "session_dir": str(tmp_path / "sessions"),
            "auth_path": str(tmp_path / "auth.json"),
            "mcp_servers": {
                "github": {
                    "command": "npx",
                    "env": {"TOKEN": "keep_secret"},
                }
            },
            "future_key": {"keep": 1},
        },
    )

    async def scenario() -> tuple[
        RpcSettingsReported,
        RpcSettingsReported,
        RpcSettingsReported,
        bool | None,
    ]:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            config = WispConfig.from_env(
                provider="fake",
                session_dir=tmp_path / "sessions",
                auth_path=tmp_path / "auth.json",
                project_dir=project,
                trusted=False,
            )
            proj_cfg = RpcProjectConfiguration(
                startup_config=config,
                startup_trusted=False,
                config_overrides=_ConfigOverrides(
                    session_dir=tmp_path / "sessions",
                    auth_path=tmp_path / "auth.json",
                ),
                project_context_root=project,
                runtime_builder=lambda _cfg: anyio.sleep(0),  # type: ignore[arg-type, return-value]
                configure_overrides=fixture.configure_overrides,
            )
            # In-session override on web_search should be cleared when user updates web_search.
            fixture.configure_overrides.web_search = False
            reloader = RpcSettingsReloader(project=proj_cfg)

            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(
                    id="upd-1",
                    web_search=True,
                    protected_paths=(),
                    retry=RpcRetrySettingsInput(max_retries=4, base_delay_seconds=1.0),
                    clear=("effort",),
                ),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            first_report = next(
                e
                for e in fixture.events
                if isinstance(e, RpcSettingsReported) and e.command_id == "upd-1"
            )
            override_after_upd1 = fixture.configure_overrides.web_search

            # Clear protected_paths so built-in defaults return while keeping readonly keys.
            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(id="upd-2", clear=("protected_paths",)),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            second_report = next(
                e
                for e in fixture.events
                if isinstance(e, RpcSettingsReported) and e.command_id == "upd-2"
            )

            # Custom openai_compatible + provider requires restart rather than failing disk update.
            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(
                    id="upd-3",
                    provider="local-llm",
                    openai_compatible=RpcOpenAICompatibleSettingsInput(
                        provider_name="local-llm",
                        base_url="http://127.0.0.1:8080/v1",
                        default_model="qwen",
                        requires_api_key=False,
                    ),
                ),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            third_report = next(
                e
                for e in fixture.events
                if isinstance(e, RpcSettingsReported) and e.command_id == "upd-3"
            )
            return first_report, second_report, third_report, override_after_upd1
        finally:
            await fixture.runtime.aclose()

    r1, r2, r3, web_search_override_after = anyio.run(scenario)
    assert web_search_override_after is None
    assert "web_search" in r1.settings.applied
    assert "protected_paths" in r1.settings.restart_required
    assert "retry" in r1.settings.restart_required
    assert "retry_policy" not in r1.settings.restart_required
    assert r1.settings.user.protected_paths == ()
    assert r1.settings.user.effort is None
    assert r1.settings.effective.web_search is True

    assert r2.settings.user.protected_paths is None
    assert "protected_paths" not in r2.settings.restart_required
    raw = json.loads(settings_file.read_text(encoding="utf-8"))
    assert raw["future_key"] == {"keep": 1}
    assert raw["mcp_servers"]["github"]["env"]["TOKEN"] == "keep_secret"
    assert raw["session_dir"] == str(tmp_path / "sessions")
    assert raw["auth_path"] == str(tmp_path / "auth.json")
    assert "protected_paths" not in raw

    assert r3.settings.applied == ()
    assert set(r3.settings.restart_required) == {"openai_compatible", "provider"}
    assert r3.settings.user.provider == "local-llm"
    assert r3.settings.effective.provider == "fake"


def test_update_settings_rejects_when_busy_or_invalid_url(tmp_path: Path) -> None:
    home = tmp_path / "home"
    settings_file = user_settings_path(home_dir=home)
    _write_json(settings_file, {"provider": "fake"})

    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            busy_cmd = _RpcRunningCommand("prompt-1", "prompt", anyio.CancelScope())
            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(id="upd-busy", web_search=True),
                running_command=busy_cmd,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                home_dir=home,
            )
            f1 = next(
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "upd-busy"
            )
            assert f1.ok is False

            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(
                    id="upd-badurl",
                    openai_compatible=RpcOpenAICompatibleSettingsInput(
                        provider_name="local-llm",
                        base_url="http://example.com/v1",
                        default_model="qwen",
                    ),
                ),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                home_dir=home,
            )
            f2 = next(
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "upd-badurl"
            )
            assert f2.ok is False
            assert f2.error is not None and "loopback" in f2.error
            assert json.loads(settings_file.read_text(encoding="utf-8")) == {"provider": "fake"}
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)


@pytest.mark.parametrize("probe_startup", [False, True])
def test_in_process_host_get_and_update_settings_round_trip(
    tmp_path: Path, probe_startup: bool
) -> None:
    from wisp.rpc.readiness import wait_for_mcp_startup

    project = tmp_path / "project"
    project.mkdir()
    record_trust(project, True)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            if probe_startup:
                snapshot = await wait_for_mcp_startup(harness.send, stream.__anext__, timeout=5)
                assert not snapshot.servers
            events1 = await _send_command(harness, stream, GetSettingsCommand(id="host-get-1"))
            f1 = next(e for e in events1 if isinstance(e, RpcCommandFinished))
            assert f1.ok is True, f1.error
            r1 = next(e for e in events1 if isinstance(e, RpcSettingsReported))
            assert r1.settings.effective.provider == "fake"

            events2 = await _send_command(
                harness,
                stream,
                UpdateSettingsCommand(
                    id="host-upd-1", auto_compaction_enabled=False, auto_session_title=False
                ),
            )
            f2 = next(e for e in events2 if isinstance(e, RpcCommandFinished))
            assert f2.ok is True, f2.error
            r2 = next(e for e in events2 if isinstance(e, RpcSettingsReported))
            assert "auto_compaction_enabled" in r2.settings.applied
            assert r2.settings.user.auto_compaction_enabled is False
            assert r2.settings.effective.auto_compaction_enabled is False
            assert "auto_session_title" in r2.settings.applied
            assert r2.settings.user.auto_session_title is False
            assert r2.settings.effective.auto_session_title is False
        finally:
            await harness.close()

    anyio.run(scenario)


def test_update_settings_rejects_invalid_live_and_partial_retry_and_rolls_back(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    project.mkdir()
    settings_file = user_settings_path(home_dir=home)
    initial = {
        "provider": "fake",
        "retry": {"max_retries": 4, "max_delay_seconds": 60.0},
    }
    _write_json(settings_file, initial)

    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            config = WispConfig.from_env(
                provider="fake",
                session_dir=tmp_path / "sessions",
                auth_path=tmp_path / "auth.json",
                project_dir=project,
                trusted=False,
            )
            proj_cfg = RpcProjectConfiguration(
                startup_config=config,
                startup_trusted=False,
                config_overrides=_ConfigOverrides(
                    session_dir=tmp_path / "sessions",
                    auth_path=tmp_path / "auth.json",
                ),
                project_context_root=project,
                runtime_builder=lambda _cfg: anyio.sleep(0),  # type: ignore[arg-type, return-value]
                configure_overrides=fixture.configure_overrides,
            )
            reloader = RpcSettingsReloader(project=proj_cfg)
            fixture.configure_overrides.provider = "fake"
            fixture.configure_overrides.effort = "high"
            fixture.configure_overrides.has_effort = True
            fixture.configure_overrides.subagent_model = "fake"
            fixture.configure_overrides.has_subagent_model = True

            invalid_commands = [
                UpdateSettingsCommand(id="bad-prov", provider="nonexistent"),
                UpdateSettingsCommand(id="bad-eff", effort="bogus"),
                UpdateSettingsCommand(id="bad-sub", subagent_model="unknown-model"),
                UpdateSettingsCommand(
                    id="bad-retry",
                    retry=RpcRetrySettingsInput(base_delay_seconds=120.0),
                ),
            ]
            for cmd in invalid_commands:
                await handle_rpc_update_settings_command(
                    cmd,
                    running_command=None,
                    agent=fixture.agent,
                    runtime=fixture.runtime,
                    sessions=fixture.sessions,
                    configure_overrides=fixture.configure_overrides,
                    write_event=fixture.writer,
                    project_configuration=proj_cfg,
                    settings_reloader=reloader,
                    home_dir=home,
                )
                finished = next(
                    e
                    for e in fixture.events
                    if isinstance(e, RpcCommandFinished) and e.command_id == cmd.id
                )
                assert finished.ok is False, f"{cmd.id} unexpectedly succeeded"
                assert json.loads(settings_file.read_text(encoding="utf-8")) == initial
                assert fixture.configure_overrides.provider == "fake"
                assert fixture.configure_overrides.effort == "high"
                assert fixture.configure_overrides.subagent_model == "fake"

            # Valid partial retry update preserves sibling retry keys and restarts cleanly.
            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(
                    id="ok-retry",
                    retry=RpcRetrySettingsInput(base_delay_seconds=2.0),
                ),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            ok_fin = next(
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "ok-retry"
            )
            assert ok_fin.ok is True, ok_fin.error
            raw = json.loads(settings_file.read_text(encoding="utf-8"))
            assert raw["retry"] == {
                "max_retries": 4,
                "max_delay_seconds": 60.0,
                "base_delay_seconds": 2.0,
            }
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)


def test_tui_settings_effective_values_env_override_and_coordinator_idle_check(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    project.mkdir()
    _write_json(
        user_settings_path(home_dir=home),
        {
            "provider": "fake",
            "tui_images": "kitty",
            "tui_keybindings": {"submit": ["enter"]},
        },
    )
    monkeypatch.setenv("WISP_TUI_IMAGES", "sixel")

    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            config = WispConfig.from_env(
                provider="fake",
                session_dir=tmp_path / "sessions",
                auth_path=tmp_path / "auth.json",
                project_dir=project,
                trusted=False,
            )
            proj_cfg = RpcProjectConfiguration(
                startup_config=config,
                startup_trusted=False,
                config_overrides=_ConfigOverrides(
                    session_dir=tmp_path / "sessions",
                    auth_path=tmp_path / "auth.json",
                ),
                project_context_root=project,
                runtime_builder=lambda _cfg: anyio.sleep(0),  # type: ignore[arg-type, return-value]
                configure_overrides=fixture.configure_overrides,
            )
            reloader = RpcSettingsReloader(
                project=proj_cfg,
                startup_keybindings=None,
                startup_tui_images="kitty",
                startup_tui_keybindings={"submit": ["enter"]},
                has_startup_tui_snapshot=True,
            )

            await handle_rpc_get_settings_command(
                GetSettingsCommand(id="tui-get"),
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            r_get = next(
                e
                for e in fixture.events
                if isinstance(e, RpcSettingsReported) and e.command_id == "tui-get"
            )
            assert r_get.settings.effective.tui_images == "sixel"
            assert {"field": "tui_images", "source": "env"} in [
                {"field": item.field, "source": item.source} for item in r_get.settings.overrides
            ]

            monkeypatch.delenv("WISP_TUI_IMAGES")
            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(
                    id="tui-upd",
                    tui_images="halfblock",
                    tui_keybindings={"submit": ("ctrl+enter",)},
                ),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            r_upd = next(
                e
                for e in fixture.events
                if isinstance(e, RpcSettingsReported) and e.command_id == "tui-upd"
            )
            assert r_upd.settings.user.tui_images == "halfblock"
            assert r_upd.settings.effective.tui_images == "kitty"
            assert r_upd.settings.effective.tui_keybindings == {"submit": ("enter",)}
            assert set(r_upd.settings.restart_required) == {"tui_images", "tui_keybindings"}

            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(
                    id="tui-rev",
                    tui_images="kitty",
                    tui_keybindings={"submit": ("enter",)},
                ),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            r_rev = next(
                e
                for e in fixture.events
                if isinstance(e, RpcSettingsReported) and e.command_id == "tui-rev"
            )
            assert r_rev.settings.restart_required == ()

            # Coordinator rejects update_settings immediately when active work is present.
            fixture.coordinator.running_command = _RpcRunningCommand(
                "prompt-1", "prompt", anyio.CancelScope()
            )
            rejected: list[tuple[str, str]] = []

            async def record_reject(cmd: ParsedRpcCommand, reason: str) -> None:
                rejected.append((cmd.command_type, reason))

            await fixture.coordinator.handle_event(
                _RpcInputCommand(
                    command=ParsedRpcCommand.from_known(
                        UpdateSettingsCommand(id="upd-coord-busy", web_search=True)
                    )
                ),
                dispatch=preserve_running_command,
                reject=record_reject,
            )
            assert rejected == [
                (
                    "update_settings",
                    "Settings updates are idle-only; wait for active work to finish",
                )
            ]
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)


def test_settings_during_mcp_startup_report_the_readiness_event(tmp_path: Path) -> None:
    from wisp.mcp.config import McpServerConfig

    async def scenario() -> None:
        home = tmp_path / "home"
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            fixture.runtime.prepare_deferred_mcp_servers(
                (McpServerConfig(name="pending", command="stub"),)
            )
            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(id="early", web_search=True),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                home_dir=home,
            )
            finished = next(e for e in fixture.events if isinstance(e, RpcCommandFinished))
            assert not finished.ok and "mcp.status.updated" in (finished.error or "")
            assert not user_settings_path(home_dir=home).exists()
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)


def test_update_settings_rejects_malformed_trusted_project_before_writing(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    settings_file = user_settings_path(home_dir=home)
    _write_json(settings_file, {"provider": "fake", "web_search": False})
    project_file = project / ".wisp" / "settings.json"
    project_file.parent.mkdir(parents=True, exist_ok=True)
    project_file.write_text("{malformed project json", encoding="utf-8")

    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path / "sessions")
        try:
            config = WispConfig.from_env(
                provider="fake",
                session_dir=tmp_path / "sessions",
                auth_path=tmp_path / "auth.json",
                project_dir=project,
                trusted=True,
            )
            proj_cfg = RpcProjectConfiguration(
                startup_config=config,
                startup_trusted=True,
                config_overrides=_ConfigOverrides(
                    session_dir=tmp_path / "sessions",
                    auth_path=tmp_path / "auth.json",
                ),
                project_context_root=project,
                runtime_builder=lambda _cfg: anyio.sleep(0),  # type: ignore[arg-type, return-value]
                configure_overrides=fixture.configure_overrides,
            )
            reloader = RpcSettingsReloader(project=proj_cfg)

            await handle_rpc_get_settings_command(
                GetSettingsCommand(id="get-bad-proj"),
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            get_fin = next(
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "get-bad-proj"
            )
            assert get_fin.ok is True, get_fin.error

            await handle_rpc_update_settings_command(
                UpdateSettingsCommand(id="upd-bad-proj", web_search=True),
                running_command=None,
                agent=fixture.agent,
                runtime=fixture.runtime,
                sessions=fixture.sessions,
                configure_overrides=fixture.configure_overrides,
                write_event=fixture.writer,
                project_configuration=proj_cfg,
                settings_reloader=reloader,
                home_dir=home,
            )
            upd_fin = next(
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "upd-bad-proj"
            )
            assert upd_fin.ok is False
            assert json.loads(settings_file.read_text(encoding="utf-8")) == {
                "provider": "fake",
                "web_search": False,
            }
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)
