"""RPC working-directory moves across broad roots, container folders, and projects."""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.support.rpc import InProcessRpcHost
from wisp.coding.prompt import find_project_context_root
from wisp.events import (
    KnownWispEvent,
    PermissionMode,
    RpcCommandFinished,
    RpcPermissionsReported,
    SessionDirectoryChanged,
)
from wisp.rpc.commands import ChangeDirectoryCommand, SelectSessionCommand
from wisp.rpc.host import InProcessOptions
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.trust.permissions import save_command_allow_rule, save_permission_mode
from wisp.trust.records import record_trust


async def _send_and_wait(
    host: InProcessRpcHost, command: ChangeDirectoryCommand | SelectSessionCommand
) -> list[KnownWispEvent]:
    await host.send(command)
    seen: list[KnownWispEvent] = []
    async for event in host.events():
        seen.append(event)
        if isinstance(event, RpcCommandFinished) and event.command_id == command.id:
            return seen
    raise AssertionError(f"Command {command.id} did not finish")


def _init_project(
    path: Path, *, trusted: bool | None = True, mode: PermissionMode | None = None
) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    (path / "pyproject.toml").write_text("[project]\nname = 'demo'\n", encoding="utf-8")
    if trusted is not None:
        record_trust(path, trusted=trusted)
    if mode is not None:
        save_permission_mode(path, mode)
    return path.resolve()


def test_find_project_context_root_returns_none_without_markers() -> None:
    home = Path.home().resolve()
    # A stray marker in HOME must never count as a project root for children.
    (home / "package.json").write_text("{}\n", encoding="utf-8")
    plain = (home / "Study" / "notes").resolve()
    plain.mkdir(parents=True)

    assert find_project_context_root(home) is None
    assert find_project_context_root(plain) is None

    project = (home / "Study" / "repo").resolve()
    (project / "src").mkdir(parents=True)
    (project / "pyproject.toml").write_text("[project]\nname = 'repo'\n", encoding="utf-8")
    assert find_project_context_root(project / "src") == project


@pytest.mark.asyncio
async def test_cd_from_home_enters_project_and_loads_permissions(tmp_path: Path) -> None:
    home = Path.home().resolve()
    (home / "package.json").write_text("{}\n", encoding="utf-8")

    project = _init_project(home / "Study" / "QuantRL-Lab", trusted=True, mode="yolo")
    save_command_allow_rule(project, "cargo test")
    (project / "src").mkdir()

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=tmp_path / "sessions",
        options=InProcessOptions(cwd=home),
    )
    try:
        initial = host.host.approval_policy.permissions_snapshot()
        assert initial.session_only_yolo is True
        assert initial.mode == "ask"
        assert host.host.agent.project_context_root == home

        events = await _send_and_wait(host, ChangeDirectoryCommand(id="cd-proj", path=str(project)))

        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is True
        reported = [e for e in events if isinstance(e, RpcPermissionsReported)]
        assert len(reported) == 1
        snapshot = reported[0].permissions
        assert snapshot.mode == "yolo"
        assert snapshot.saved_mode == "yolo"
        assert snapshot.session_only_yolo is False
        assert snapshot.project_path == project
        assert snapshot.command_allow_rules == ("cargo test",)
        assert host.host.agent.project_context_root == project
        assert host.host.agent.tool_context.cwd == project
        assert host.host.agent.trusted is True
    finally:
        await host.close()


@pytest.mark.asyncio
async def test_cd_from_home_to_container_then_project_switches_each_time(tmp_path: Path) -> None:
    home = Path.home().resolve()

    container = (home / "Study").resolve()
    container.mkdir()
    notes = (container / "notes").resolve()
    notes.mkdir()
    project = _init_project(container / "QuantRL-Lab", trusted=True, mode="yolo")
    (project / "src").mkdir()

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=tmp_path / "sessions",
        options=InProcessOptions(cwd=home),
    )
    try:
        # 1. Move from home into plain container folder -> leaves broad root.
        events = await _send_and_wait(
            host, ChangeDirectoryCommand(id="cd-study", path=str(container))
        )
        assert any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == container
        assert host.host.approval_policy.permissions_snapshot().session_only_yolo is False
        assert host.host.approval_policy.permissions_snapshot().mode == "ask"

        # 2. Move into a markerless subfolder of a non-broad root -> stays in container.
        events = await _send_and_wait(host, ChangeDirectoryCommand(id="cd-notes", path=str(notes)))
        assert not any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == container
        assert host.host.agent.tool_context.cwd == notes

        # 3. Move from container into project -> enters project and loads saved YOLO.
        events = await _send_and_wait(host, ChangeDirectoryCommand(id="cd-lab", path=str(project)))
        assert any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == project
        assert host.host.approval_policy.permissions_snapshot().mode == "yolo"

        # 4. Move inside same project -> stays in project without re-reporting permissions.
        events = await _send_and_wait(
            host, ChangeDirectoryCommand(id="cd-src", path=str(project / "src"))
        )
        assert not any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == project
        assert host.host.agent.tool_context.cwd == project / "src"

        # 5. Move back up to container -> leaves project and drops its YOLO mode.
        events = await _send_and_wait(host, ChangeDirectoryCommand(id="cd-up", path=str(container)))
        assert any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == container
        assert host.host.approval_policy.permissions_snapshot().mode == "ask"
    finally:
        await host.close()


@pytest.mark.asyncio
async def test_cd_into_undecided_child_from_yolo_home_drops_session_grants(
    tmp_path: Path,
) -> None:
    home = Path.home().resolve()
    untrusted_project = _init_project(home / "Study" / "untrusted", trusted=None, mode=None)

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=tmp_path / "sessions",
        options=InProcessOptions(cwd=home),
    )
    try:
        host.host.approval_policy.set_permissions("yolo")
        assert host.host.approval_policy.permissions_snapshot().mode == "yolo"

        events = await _send_and_wait(
            host, ChangeDirectoryCommand(id="cd-untrusted", path=str(untrusted_project))
        )
        assert any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == untrusted_project
        assert host.host.agent.trusted is False
        assert host.host.trust_gate.decision is None
        assert host.host.approval_policy.permissions_snapshot().mode == "ask"
        assert host.host.approval_policy.permissions_snapshot().session_only_yolo is False
    finally:
        await host.close()


@pytest.mark.asyncio
async def test_cd_inside_non_git_project_with_subfolder_readme_stays_in_project(
    tmp_path: Path,
) -> None:
    home = Path.home().resolve()
    project = _init_project(home / "outer", trusted=True, mode="yolo")
    docs = (project / "docs").resolve()
    docs.mkdir()
    (docs / "README.md").write_text("# Docs\n", encoding="utf-8")
    alias = home / "outer-link"
    alias.symlink_to(project)

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=tmp_path / "sessions",
        options=InProcessOptions(cwd=project),
    )
    try:
        events = await _send_and_wait(host, ChangeDirectoryCommand(id="cd-docs", path=str(docs)))
        assert not any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == project
        assert host.host.agent.tool_context.cwd == docs
        assert host.host.agent.trusted is True
        assert host.host.approval_policy.permissions_snapshot().mode == "yolo"

        # Symlink spelling of the same project stays in-project without re-reporting.
        events = await _send_and_wait(
            host, ChangeDirectoryCommand(id="cd-link", path=str(alias / "docs"))
        )
        assert not any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == project
    finally:
        await host.close()


@pytest.mark.asyncio
async def test_restore_from_home_enters_recorded_project(tmp_path: Path) -> None:
    home = Path.home().resolve()
    project = _init_project(home / "Study" / "QuantRL-Lab", trusted=True, mode="yolo")
    sessions = tmp_path / "sessions"

    store = JsonlSessionStore(sessions)
    recorded_session = store.create()
    await recorded_session.append_event(
        SessionDirectoryChanged(session_id=recorded_session.session_id, cwd=project)
    )

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=sessions,
        options=InProcessOptions(cwd=home),
    )
    try:
        assert host.host.agent.project_context_root == home
        assert host.host.approval_policy.permissions_snapshot().session_only_yolo is True

        events = await _send_and_wait(
            host,
            SelectSessionCommand(id="sel-1", session_id=recorded_session.session_id),
        )
        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is True
        assert host.host.agent.project_context_root == project
        assert host.host.agent.tool_context.cwd == project
        assert host.host.approval_policy.permissions_snapshot().mode == "yolo"
        assert host.host.approval_policy.permissions_snapshot().session_only_yolo is False
    finally:
        await host.close()


@pytest.mark.asyncio
async def test_cd_inside_git_root_stays_in_project_during_git_timeout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import wisp.coding.prompt.project_root as project_root_module

    home = Path.home().resolve()
    repo = (home / "git-only-repo").resolve()
    (repo / ".git").mkdir(parents=True)
    docs = (repo / "docs").resolve()
    docs.mkdir()
    (docs / "README.md").write_text("# Docs\n", encoding="utf-8")
    record_trust(repo, trusted=True)
    save_permission_mode(repo, "yolo")

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=tmp_path / "sessions",
        options=InProcessOptions(cwd=repo, project_context_root=repo),
    )
    try:
        # Simulate a transient `git rev-parse` timeout during `/cd docs`.
        monkeypatch.setattr(project_root_module, "run_git", lambda *_args, **_kwargs: None)

        events = await _send_and_wait(host, ChangeDirectoryCommand(id="cd-docs", path=str(docs)))
        assert not any(isinstance(e, RpcPermissionsReported) for e in events)
        assert host.host.agent.project_context_root == repo
        assert host.host.agent.tool_context.cwd == docs
        assert host.host.agent.trusted is True
        assert host.host.approval_policy.permissions_snapshot().mode == "yolo"
    finally:
        await host.close()


@pytest.mark.asyncio
async def test_startup_resume_from_untrusted_container_resolves_restored_project_settings(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import wisp.rpc.host as rpc_host_module

    home = Path.home().resolve()
    container = (home / "Study").resolve()
    container.mkdir(parents=True)
    project = _init_project(container / "QuantRL-Lab", trusted=True, mode="yolo")
    sessions = tmp_path / "sessions"

    store = JsonlSessionStore(sessions)
    recorded_session = store.create()
    await recorded_session.append_event(
        SessionDirectoryChanged(session_id=recorded_session.session_id, cwd=project)
    )

    seen_calls: list[tuple[Path | None, bool]] = []
    real_resolve_settings = rpc_host_module.resolve_settings

    def recording_resolve_settings(
        *,
        project_dir: Path | None = None,
        trust_project: bool = False,
    ) -> object:
        seen_calls.append((project_dir, trust_project))
        return real_resolve_settings(project_dir=project_dir, trust_project=trust_project)

    monkeypatch.setattr(rpc_host_module, "resolve_settings", recording_resolve_settings)

    host = await InProcessRpcHost.from_environment(
        provider="fake",
        model="",
        session_dir=sessions,
        options=InProcessOptions(cwd=container, resume=recorded_session.session_id),
    )
    try:
        assert host.host.agent.project_context_root == project
        assert host.host.agent.trusted is True
        assert seen_calls == [(project, True)]
    finally:
        await host.close()
