"""Tests for upfront ``get_trust``, ``set_trust``, and ``forget_trust`` RPC commands."""

from __future__ import annotations

import json
import sys
from collections.abc import AsyncIterator
from pathlib import Path

import anyio
from pytest import MonkeyPatch

from tests.rpc.test_trust import _parsed_input
from tests.support.rpc import (
    InProcessRpcHost,
    build_rpc_executor_fixture,
)
from wisp.events import (
    KnownWispEvent,
    ProjectConfigApplied,
    ProjectFilesInvalidated,
    RpcCommandFinished,
    RpcTrustReported,
    SkillCatalogUpdated,
    TrustRequested,
    TrustState,
    WispEvent,
)
from wisp.rpc.commands import (
    ChangeDirectoryCommand,
    ForgetTrustCommand,
    GetTrustCommand,
    PromptCommand,
    RpcCommand,
    SetTrustCommand,
    TrustCommand,
)
from wisp.rpc.handlers.trust import handle_rpc_set_trust_command
from wisp.rpc.host import InProcessOptions
from wisp.trust.records import GLOBAL_TRUST_PATH, is_trusted, record_trust


def _write_project_skill(project: Path, name: str = "demo-skill") -> None:
    skill_file = project / ".wisp" / "skills" / name / "SKILL.md"
    skill_file.parent.mkdir(parents=True, exist_ok=True)
    skill_file.write_text(
        f"---\nname: {name}\ndescription: Project skill for trust tests\n---\n\nInstructions.\n",
        encoding="utf-8",
    )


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


def test_get_trust_reports_upfront_states(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    project = tmp_path / "project"
    project.mkdir()

    async def scenario(
        target_dir: Path,
        *,
        env_trust: str | None = None,
        saved: bool | None = None,
        legacy_broad_record: bool = False,
    ) -> RpcTrustReported:
        trust_path = GLOBAL_TRUST_PATH.expanduser().resolve(strict=False)
        if trust_path.exists():
            trust_path.unlink()
        if legacy_broad_record:
            trust_path.parent.mkdir(parents=True, exist_ok=True)
            trust_path.write_text(
                json.dumps(
                    {
                        target_dir.expanduser().resolve(strict=False).as_posix(): {
                            "trusted": True,
                            "decided_at": "2026-01-01T00:00:00Z",
                        }
                    }
                ),
                encoding="utf-8",
            )
        elif saved is not None:
            record_trust(target_dir, saved)
        if env_trust is None:
            monkeypatch.delenv("WISP_TRUST", raising=False)
        else:
            monkeypatch.setenv("WISP_TRUST", env_trust)

        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=target_dir, project_context_root=target_dir),
        )
        stream = harness.events()
        try:
            events = await _send_command(harness, stream, GetTrustCommand(id="trust-1"))
        finally:
            await harness.close()
        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is True, finished.error
        return next(e for e in events if isinstance(e, RpcTrustReported))

    undecided = anyio.run(scenario, project)
    assert undecided.trust.project_path == project.resolve()
    assert undecided.trust.trusted is False
    assert undecided.trust.decision is None
    assert undecided.trust.saved is None
    assert undecided.trust.broad_root is False
    assert undecided.trust.ignored_saved_trust is False

    trusted = anyio.run(lambda: scenario(project, saved=True))
    assert trusted.trust.trusted is True
    assert trusted.trust.decision is True
    assert trusted.trust.saved is True

    distrusted = anyio.run(lambda: scenario(project, saved=False))
    assert distrusted.trust.trusted is False
    assert distrusted.trust.decision is False
    assert distrusted.trust.saved is False

    overridden = anyio.run(lambda: scenario(project, saved=True, env_trust="0"))
    assert overridden.trust.trusted is False
    assert overridden.trust.decision is False
    assert overridden.trust.saved is True
    assert overridden.trust.env_override is False

    broad = anyio.run(lambda: scenario(Path.home(), legacy_broad_record=True))
    assert broad.trust.trusted is False
    assert broad.trust.decision is None
    assert broad.trust.saved is None
    assert broad.trust.broad_root is True
    assert broad.trust.ignored_saved_trust is True


def test_set_trust_promotes_persists_and_prevents_prompt_request(tmp_path: Path) -> None:
    project = tmp_path / "project"
    (project / ".wisp").mkdir(parents=True)
    (project / ".wisp" / "settings.json").write_text(
        json.dumps({"model": "project-trusted-model"}),
        encoding="utf-8",
    )
    _write_project_skill(project, "trusted-skill")

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            assert harness.host.agent.trusted is False
            events = await _send_command(harness, stream, SetTrustCommand(id="set-1", trusted=True))
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is True, finished.error
            assert any(isinstance(e, ProjectFilesInvalidated) for e in events)
            applied = next(e for e in events if isinstance(e, ProjectConfigApplied))
            assert applied.model == "project-trusted-model"
            skills = next(e for e in events if isinstance(e, SkillCatalogUpdated))
            assert skills.catalog.project_trusted is True
            assert [
                entry.name for entry in skills.catalog.entries if entry.source.startswith("project")
            ] == ["trusted-skill"]
            report = next(e for e in events if isinstance(e, RpcTrustReported))
            assert report.trust.trusted is True
            assert report.trust.decision is True
            assert report.trust.saved is True
            assert is_trusted(project) is True

            prompt_events = await _send_command(
                harness, stream, PromptCommand(id="prompt-1", prompt="hello")
            )
            assert not any(isinstance(e, TrustRequested) for e in prompt_events)
            prompt_finished = next(e for e in prompt_events if isinstance(e, RpcCommandFinished))
            assert prompt_finished.ok is True, prompt_finished.error
        finally:
            await harness.close()

    anyio.run(scenario)


def test_set_trust_transient_and_downgrade_to_untrusted(tmp_path: Path) -> None:
    project = tmp_path / "project"
    _write_project_skill(project, "temp-skill")
    trust_path = GLOBAL_TRUST_PATH.expanduser().resolve(strict=False)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            transient_events = await _send_command(
                harness, stream, SetTrustCommand(id="set-temp", trusted=True, transient=True)
            )
            transient_report = next(e for e in transient_events if isinstance(e, RpcTrustReported))
            assert transient_report.trust.trusted is True
            assert transient_report.trust.decision is True
            assert transient_report.trust.saved is None
            assert not trust_path.exists()

            untrust_events = await _send_command(
                harness, stream, SetTrustCommand(id="set-no", trusted=False)
            )
            skills = next(e for e in untrust_events if isinstance(e, SkillCatalogUpdated))
            assert skills.catalog.project_trusted is False
            assert [
                entry.name for entry in skills.catalog.entries if entry.source.startswith("project")
            ] == []
            untrust_report = next(e for e in untrust_events if isinstance(e, RpcTrustReported))
            assert untrust_report.trust.trusted is False
            assert untrust_report.trust.decision is False
            assert untrust_report.trust.saved is False
            assert is_trusted(project) is False
        finally:
            await harness.close()

    anyio.run(scenario)


def test_set_trust_broad_root_stays_session_only(tmp_path: Path) -> None:
    home = Path.home()
    trust_path = GLOBAL_TRUST_PATH.expanduser().resolve(strict=False)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=home, project_context_root=home),
        )
        stream = harness.events()
        try:
            events = await _send_command(
                harness, stream, SetTrustCommand(id="set-home", trusted=True, transient=False)
            )
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is True, finished.error
            report = next(e for e in events if isinstance(e, RpcTrustReported))
            assert report.trust.trusted is True
            assert report.trust.decision is True
            assert report.trust.saved is None
            assert report.trust.broad_root is True
            assert not trust_path.exists()
        finally:
            await harness.close()

    anyio.run(scenario)


def test_set_trust_respects_env_override_and_atomic_invalid_settings(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    project = tmp_path / "project"
    (project / ".wisp").mkdir(parents=True)
    (project / ".wisp" / "settings.json").write_text(
        json.dumps({"provider": "unregistered-provider"}),
        encoding="utf-8",
    )

    user_settings = Path.home() / ".wisp" / "settings.json"
    user_settings.parent.mkdir(parents=True, exist_ok=True)
    user_settings.write_text(json.dumps({"provider": "fake"}), encoding="utf-8")

    async def atomic_failure_scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            events = await _send_command(
                harness, stream, SetTrustCommand(id="set-bad", trusted=True)
            )
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is False
            assert harness.host.agent.trusted is False
            assert is_trusted(project) is None
        finally:
            await harness.close()

    anyio.run(atomic_failure_scenario)

    monkeypatch.setenv("WISP_TRUST", "0")

    async def env_override_scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            events = await _send_command(
                harness, stream, SetTrustCommand(id="set-env", trusted=True)
            )
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is False
            assert finished.error is not None and "WISP_TRUST" in finished.error
            assert harness.host.agent.trusted is False
            assert is_trusted(project) is None
        finally:
            await harness.close()

    anyio.run(env_override_scenario)


def test_forget_trust_clears_record_and_directory_cache(tmp_path: Path) -> None:
    project_a = tmp_path / "project-a"
    project_b = tmp_path / "project-b"
    project_a.mkdir()
    project_b.mkdir()
    _write_project_skill(project_a, "skill-a")
    record_trust(project_a, True)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project_a, project_context_root=project_a),
        )
        stream = harness.events()
        try:
            assert harness.host.agent.trusted is True
            events = await _send_command(harness, stream, ForgetTrustCommand(id="forget-a"))
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is True, finished.error
            report = next(e for e in events if isinstance(e, RpcTrustReported))
            assert report.trust.trusted is False
            assert report.trust.decision is None
            assert report.trust.saved is None
            assert is_trusted(project_a) is None
            assert harness.host.agent.trusted is False

            await _send_command(
                harness, stream, ChangeDirectoryCommand(id="cd-b", path=str(project_b))
            )
            await _send_command(
                harness, stream, ChangeDirectoryCommand(id="cd-a", path=str(project_a))
            )
            back_events = await _send_command(harness, stream, GetTrustCommand(id="get-a"))
            back_report = next(e for e in back_events if isinstance(e, RpcTrustReported))
            assert back_report.trust.trusted is False
            assert back_report.trust.decision is None
            assert back_report.trust.saved is None
        finally:
            await harness.close()

    anyio.run(scenario)


def test_forget_trust_removes_ignored_broad_root_record(tmp_path: Path) -> None:
    home = Path.home()
    trust_path = GLOBAL_TRUST_PATH.expanduser().resolve(strict=False)
    trust_path.parent.mkdir(parents=True, exist_ok=True)
    trust_path.write_text(
        json.dumps(
            {
                home.resolve(strict=False).as_posix(): {
                    "trusted": True,
                    "decided_at": "2026-01-01T00:00:00Z",
                }
            }
        ),
        encoding="utf-8",
    )

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=home, project_context_root=home),
        )
        stream = harness.events()
        try:
            events = await _send_command(harness, stream, ForgetTrustCommand(id="forget-home"))
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is True, finished.error
            report = next(e for e in events if isinstance(e, RpcTrustReported))
            assert report.trust.broad_root is True
            assert report.trust.ignored_saved_trust is False
            assert json.loads(trust_path.read_text(encoding="utf-8")) == {}
        finally:
            await harness.close()

    anyio.run(scenario)


def test_get_trust_bypasses_active_prompt_while_mutations_wait(tmp_path: Path) -> None:
    project = tmp_path / "project"
    project.mkdir()

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            await harness.send(PromptCommand(id="prompt-1", prompt="hello"))
            request_id: str | None = None
            with anyio.fail_after(10):
                async for event in stream:
                    if isinstance(event, TrustRequested):
                        request_id = event.request_id
                        break
            assert request_id is not None

            # Prompt is running and blocked on trust; set_trust must queue, while
            # get_trust runs immediately before set_trust or prompt finishes.
            await harness.send(SetTrustCommand(id="set-queued", trusted=False))
            await harness.send(GetTrustCommand(id="get-now"))

            seen_order: list[str] = []
            with anyio.fail_after(10):
                async for event in stream:
                    if isinstance(event, RpcTrustReported):
                        seen_order.append(f"trust:{event.command_id}")
                    if isinstance(event, RpcCommandFinished):
                        seen_order.append(f"finished:{event.command_id}")
                        if event.command_id == "get-now":
                            assert event.ok is True
                            break
            assert seen_order == ["trust:get-now", "finished:get-now"]

            await harness.send(TrustCommand(id="answer-1", request_id=request_id, trusted=True))
            completion_order: list[str] = []
            with anyio.fail_after(10):
                async for event in stream:
                    if isinstance(event, RpcCommandFinished):
                        completion_order.append(event.command_id)
                        if event.command_id == "set-queued":
                            assert event.ok is True
                            break
            assert completion_order.index("prompt-1") < completion_order.index("set-queued")
        finally:
            await harness.close()

    anyio.run(scenario)


def test_direct_executor_rejects_set_or_forget_trust_when_busy(tmp_path: Path) -> None:
    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path)
        send, receive = anyio.create_memory_object_stream(4)
        async with send, receive, anyio.create_task_group() as task_group:
            executor = fixture.executor(task_group=task_group, send=send)
            dummy_cancel = anyio.CancelScope()
            from wisp.rpc.coordinator import _RpcRunningCommand

            running = _RpcRunningCommand(
                command_id="prompt-1",
                command_type="prompt",
                cancel_scope=dummy_cancel,
            )
            await executor.dispatch_parsed(
                _parsed_input({"id": "set-busy", "type": "set_trust", "trusted": True}),
                running,
            )
            await executor.dispatch_parsed(
                _parsed_input({"id": "forget-busy", "type": "forget_trust"}),
                running,
            )
            task_group.cancel_scope.cancel()
        finished = [e for e in fixture.events if isinstance(e, RpcCommandFinished)]
        assert [(e.command_id, e.ok) for e in finished] == [
            ("set-busy", False),
            ("forget-busy", False),
        ]

    anyio.run(scenario)


def test_forget_trust_preserves_saved_trust_when_untrusted_rebuild_fails(tmp_path: Path) -> None:
    project = tmp_path / "project"
    (project / ".wisp").mkdir(parents=True)
    (project / ".wisp" / "settings.json").write_text(
        json.dumps({"provider": "fake"}),
        encoding="utf-8",
    )
    user_settings = Path.home() / ".wisp" / "settings.json"
    user_settings.parent.mkdir(parents=True, exist_ok=True)
    user_settings.write_text(
        json.dumps({"provider": "unregistered-provider"}),
        encoding="utf-8",
    )
    record_trust(project, True)

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            assert harness.host.agent.trusted is True
            events = await _send_command(harness, stream, ForgetTrustCommand(id="forget-fail"))
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is False
            assert finished.error is not None
            assert harness.host.agent.trusted is True
            assert is_trusted(project) is True

            after_events = await _send_command(harness, stream, GetTrustCommand(id="get-after"))
            report = next(e for e in after_events if isinstance(e, RpcTrustReported))
            assert report.trust.trusted is True
            assert report.trust.decision is True
            assert report.trust.saved is True
        finally:
            await harness.close()

    anyio.run(scenario)


def test_forget_trust_under_env_override_clears_saved_record_keeps_env_trust(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    project = tmp_path / "project"
    project.mkdir()
    record_trust(project, True)
    monkeypatch.setenv("WISP_TRUST", "1")

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=project, project_context_root=project),
        )
        stream = harness.events()
        try:
            events = await _send_command(harness, stream, ForgetTrustCommand(id="forget-env"))
            finished = next(e for e in events if isinstance(e, RpcCommandFinished))
            assert finished.ok is True, finished.error
            report = next(e for e in events if isinstance(e, RpcTrustReported))
            assert is_trusted(project) is None
            assert report.trust.trusted is True
            assert report.trust.decision is True
            assert report.trust.saved is None
            assert report.trust.env_override is True
        finally:
            await harness.close()

    anyio.run(scenario)


def test_trusted_permission_default_tracks_forget_and_project_changes(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    projects = [tmp_path / name for name in ("a", "b", "c")]
    for project in projects:
        project.mkdir()
        record_trust(project, True)
    monkeypatch.setenv("WISP_TRUST", "1")
    settings = Path.home() / ".wisp" / "settings.json"
    settings.write_text('{"trusted_permission_mode":"auto_commands"}')

    async def scenario() -> None:
        harness = await InProcessRpcHost.from_environment(
            provider="fake",
            session_dir=tmp_path / "sessions",
            options=InProcessOptions(cwd=projects[0], project_context_root=projects[0]),
        )
        stream = harness.events()
        policy = harness.host.approval_policy
        expected = "auto_commands" if sys.platform == "darwin" else "ask"
        try:
            assert policy.mode == expected
            await _send_command(harness, stream, ForgetTrustCommand(id="forget"))
            assert policy.mode == "ask"
            for project, mode in zip(projects[1:], (expected, "ask"), strict=True):
                events = await _send_command(
                    harness, stream, ChangeDirectoryCommand(id=project.name, path=str(project))
                )
                assert next(e for e in events if isinstance(e, RpcCommandFinished)).ok
                assert policy.mode == mode
                settings.write_text('{"trusted_permission_mode":"ask"}')
        finally:
            await harness.close()

    anyio.run(scenario)


def test_set_trust_catches_broad_project_and_snapshot_oserrors(tmp_path: Path) -> None:
    class _FailingGate:
        def __init__(self, project_path: Path, *, fail_broad: bool, fail_snapshot: bool) -> None:
            self.project_path = project_path
            self.decision: bool | None = None
            self._fail_broad = fail_broad
            self._fail_snapshot = fail_snapshot

        def reset(self, project_path: Path, *, decision: bool | None) -> None:
            self.project_path = project_path
            self.decision = decision

        def env_override(self) -> bool | None:
            return None

        async def is_broad_project(self) -> bool:
            if self._fail_broad:
                raise OSError("broad check failed")
            return False

        async def persist_decision(self, trusted: bool) -> None:
            _ = trusted

        async def forget_decision(self) -> None:
            return None

        async def snapshot(self, *, effective_trusted: bool) -> TrustState:
            if self._fail_snapshot:
                raise OSError("snapshot read failed")
            return TrustState(project_path=self.project_path.as_posix(), trusted=effective_trusted)

    async def noop_apply(
        trusted: bool,
        *,
        record: object = None,
    ) -> None:
        _ = trusted, record

    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path)
        for cmd_id, fail_broad, fail_snapshot in (
            ("set-broad-err", True, False),
            ("set-snap-err", False, True),
        ):
            fixture.events.clear()
            await handle_rpc_set_trust_command(
                SetTrustCommand(id=cmd_id, trusted=fixture.agent.trusted),
                running_command=None,
                agent=fixture.agent,
                trust_gate=_FailingGate(
                    tmp_path,
                    fail_broad=fail_broad,
                    fail_snapshot=fail_snapshot,
                ),
                apply_project_trust=noop_apply,
                record_trust_decision=None,
                write_event=fixture.events.append,
            )
            finished = next(e for e in fixture.events if isinstance(e, RpcCommandFinished))
            assert finished.command_id == cmd_id
            assert finished.ok is False
            assert finished.error is not None

    anyio.run(scenario)
