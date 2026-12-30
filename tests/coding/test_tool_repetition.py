"""Repetition feedback must never replace execution or use another session's history."""

from __future__ import annotations

from pathlib import Path

import anyio
import pytest

from tests.agent.loop.support import completed_stream, tool_call_stream
from wisp.coding.session import CodingSession
from wisp.coding.tool_repetition import REPEAT_NOTICE, SKILL_REUSE_NOTICE, previous_result
from wisp.events import ToolCallSnapshot, ToolExecutionEnded, ToolExecutionStarted, ToolResultReady
from wisp.messages import Message
from wisp.providers.events import ToolCall
from wisp.providers.fake import ScriptedProvider
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.skills.models import SkillCatalog, SkillEntry
from wisp.skills.tool import SkillTool
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.context import ToolContext
from wisp.tools.files.operations import ReadTool
from wisp.tools.policy import ToolPolicy
from wisp.tools.shell.tool import BashTool


def _session(root: Path, provider: ScriptedProvider, *, budget: int = 50000) -> CodingSession:
    registry = ToolRegistry()
    registry.register(SkillTool())
    registry.register(ReadTool())
    registry.register(BashTool())
    entry = SkillEntry(name="demo", description="Demo", source="user:wisp", root=root)
    return CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(root / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext(cwd=root, max_output_bytes=budget),
        skill_catalog=SkillCatalog(entries=(entry,)),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=ToolApprovalPolicy.approve_all(),
    )


def _skill(call_id: str, **options: object) -> ToolCall:
    return ToolCall(call_id=call_id, name="skill", arguments={"name": "demo", **options})


def test_live_skill_reuse_checks_actual_content_and_preserves_result_pairs(tmp_path: Path) -> None:
    path = tmp_path / "SKILL.md"
    header = "---\nname: demo\ndescription: Demo\n---\n"
    path.write_text(header + "Original guidance.", encoding="utf-8")
    (tmp_path / "notes.md").write_text("Supporting details.", encoding="utf-8")
    calls = [
        _skill("a"),
        _skill("b", resource="SKILL.md"),
        _skill("c"),
        _skill("d", refresh=True),
        _skill("e", resource="notes.md"),
        _skill("f"),
        _skill("g"),
    ]
    provider = ScriptedProvider(
        [*(tool_call_stream(call) for call in calls), completed_stream("done")]
    )
    session = _session(tmp_path, provider)

    async def run() -> None:
        outputs: list[str] = []
        async for event in session.run("review"):
            if isinstance(event, ToolExecutionEnded):
                outputs.append(event.output)
                if event.call_id == "e":
                    path.write_text(header + "Changed guidance.", encoding="utf-8")
                if event.call_id == "f":
                    path.unlink()
            elif isinstance(event, ToolResultReady):
                assert event.output == outputs[-1]
        assert "Original guidance" in outputs[0]
        assert outputs[1:3] == [SKILL_REUSE_NOTICE] * 2
        assert len(outputs[1]) < len(outputs[0])
        assert outputs[3] == outputs[0]
        assert "Supporting details" in outputs[4]
        assert "Changed guidance" in outputs[5]
        assert provider.calls[-1].tool_results[0].is_error
        assert [request.tool_results[0].output for request in provider.calls[1:]] == outputs

    anyio.run(run)


def test_restored_and_separate_sessions_and_explicit_invocations(tmp_path: Path) -> None:
    (tmp_path / "SKILL.md").write_text(
        "---\nname: demo\ndescription: Demo\n---\nInstructions.", encoding="utf-8"
    )
    store = JsonlSessionStore(tmp_path / "sessions")
    saved = store.create()

    async def run() -> None:
        for target, expected in [(saved, False), (saved, True), (store.create(), False)]:
            provider = ScriptedProvider(
                [tool_call_stream(_skill("same-id")), completed_stream("done")]
            )
            agent = _session(tmp_path, provider)
            results = [
                e
                async for e in agent.run("do it", session=target)
                if isinstance(e, ToolExecutionEnded)
            ]
            assert (results[0].output == SKILL_REUSE_NOTICE) is expected
        provider = ScriptedProvider([completed_stream("done")])
        agent = _session(tmp_path, provider)
        _ = [e async for e in agent.run("/skill:demo repeat", session=saved)]
        assert "Instructions." in provider.calls[0].messages[-1].content

    anyio.run(run)


def test_truncated_skill_is_not_reused(tmp_path: Path) -> None:
    (tmp_path / "SKILL.md").write_text(
        "---\nname: demo\ndescription: Demo\n---\n" + "more " * 300, encoding="utf-8"
    )
    provider = ScriptedProvider(
        [tool_call_stream(_skill("a")), tool_call_stream(_skill("b")), completed_stream("ok")]
    )

    async def run() -> None:
        agent = _session(tmp_path, provider, budget=450)
        results = [e async for e in agent.run("review") if isinstance(e, ToolExecutionEnded)]
        assert len(results) == 2 and all(
            e.truncated and e.output != SKILL_REUSE_NOTICE for e in results
        )

    anyio.run(run)


def test_repeated_read_error_still_runs_and_recovers(tmp_path: Path) -> None:
    calls = [
        ToolCall(call_id=str(i), name="read", arguments={"path": "file.txt"}) for i in range(4)
    ]
    provider = ScriptedProvider(
        [*(tool_call_stream(call) for call in calls), completed_stream("ok")]
    )

    async def run() -> None:
        agent = _session(tmp_path, provider)
        starts = []
        results = []
        async for event in agent.run("read"):
            if isinstance(event, ToolExecutionStarted):
                starts.append(event.call_id)
            if isinstance(event, ToolExecutionEnded):
                results.append(event)
                if event.call_id == "1":
                    (tmp_path / "file.txt").write_text("now present", encoding="utf-8")
                if event.call_id == "2":
                    (tmp_path / "file.txt").unlink()
        assert starts == [call.call_id for call in calls]
        assert [e.failure_code for e in results] == ["not_found", "not_found", None, "not_found"]
        assert results[1].output == results[0].output + "\n" + REPEAT_NOTICE
        assert results[1].retryable and results[1].recovery_hint == results[0].recovery_hint
        assert "now present" in results[2].output
        assert results[3].output == results[0].output

    anyio.run(run)


@pytest.mark.process
@pytest.mark.parametrize("code", [1, 126, 127])
def test_shell_retry_preserves_exit_streams_and_actual_execution(tmp_path: Path, code: int) -> None:
    calls = [
        ToolCall(
            call_id=str(i), name="bash", arguments={"command": f"printf x >> attempts; exit {code}"}
        )
        for i in range(2)
    ]
    provider = ScriptedProvider(
        [*(tool_call_stream(call) for call in calls), completed_stream("done")]
    )

    async def run() -> None:
        results = [
            e
            async for e in _session(tmp_path, provider).run("retry")
            if isinstance(e, ToolExecutionEnded)
        ]
        assert (tmp_path / "attempts").read_text() == "xx"
        assert all(
            not e.is_error and e.exit_code == code and e.stdout == e.stderr == "" for e in results
        )
        assert (REPEAT_NOTICE in results[1].output) is (code != 1)
        assert ("PATH" in results[0].output) is (code != 1)

    anyio.run(run)


@pytest.mark.process
def test_environment_feedback_requires_fresh_matching_evidence(tmp_path: Path) -> None:
    command = (
        "if test -f ready; then echo ok; "
        "else echo 'ModuleNotFoundError: No module named example' >&2; exit 1; fi"
    )
    commands = [
        command,
        command,
        "touch config",
        command,
        "touch ready",
        command,
        "rm ready",
        command,
    ]
    calls = [
        ToolCall(call_id=str(i), name="bash", arguments={"command": cmd})
        for i, cmd in enumerate(commands)
    ]
    provider = ScriptedProvider(
        [*(tool_call_stream(call) for call in calls), completed_stream("done")]
    )

    async def run() -> None:
        events = [
            e
            async for e in _session(tmp_path, provider).run("check")
            if isinstance(e, ToolExecutionEnded)
        ]
        assert [e.exit_code for e in events] == [1, 1, 0, 1, 0, 0, 0, 1]
        assert [i for i, e in enumerate(events) if REPEAT_NOTICE in e.output] == [1]

    anyio.run(run)


def test_missing_or_replaced_context_is_not_failure_memory() -> None:
    call = ToolCall(call_id="new", name="read", arguments={"path": "a"})
    original = Message(
        role="assistant",
        content="",
        tool_calls=(ToolCallSnapshot(call_id="one", name="read", arguments={"path": "a"}),),
    )
    error = Message(
        role="tool", content="failure", is_error=True, tool_call_id="one", tool_name="read"
    )
    assert previous_result(call, (original, error)) is error
    assert (
        previous_result(call, (original, error, Message(role="user", content="try again"))) is None
    )
    assert previous_result(call, (Message(role="user", content="summarized"), error)) is None
    assert (
        previous_result(call, (original, error.model_copy(update={"tool_call_id": "other"})))
        is None
    )
    assert (
        previous_result(_skill("two"), (Message(role="user", content=SKILL_REUSE_NOTICE),)) is None
    )


@pytest.mark.process
def test_transient_advice_never_replays_a_watcher(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    gh = tmp_path / "gh"
    gh.write_text(
        "#!/bin/sh\necho once >> invocations\necho 'HTTP 503: Service Unavailable' >&2\nexit 1\n"
    )
    gh.chmod(0o700)
    monkeypatch.setenv("PATH", str(tmp_path) + ":/usr/bin:/bin")
    calls = [
        ToolCall(call_id=str(i), name="bash", arguments={"command": "gh run watch 12"})
        for i in range(2)
    ]
    provider = ScriptedProvider(
        [*(tool_call_stream(call) for call in calls), completed_stream("done")]
    )

    async def run() -> None:
        events = [
            e
            async for e in _session(tmp_path, provider).run("watch")
            if isinstance(e, ToolExecutionEnded)
        ]
        assert [e.exit_code for e in events] == [1, 1]
        assert [e.stderr for e in events] == ["HTTP 503: Service Unavailable\n"] * 2
        assert "read-only" in events[0].output
        assert REPEAT_NOTICE in events[1].output
        assert (tmp_path / "invocations").read_text().splitlines() == ["once", "once"]

    anyio.run(run)


@pytest.mark.process
@pytest.mark.parametrize("operation", ["run", "start"])
def test_empty_search_summary_preserves_exit(tmp_path: Path, operation: str) -> None:
    args: dict[str, object] = {"operation": operation, "command": "grep absent /dev/null"}
    if operation == "start":
        args.update(yield_seconds=5, until="exit")
    call = ToolCall(call_id="search", name="bash", arguments=args)
    provider = ScriptedProvider([tool_call_stream(call), completed_stream("done")])

    async def run() -> None:
        results = [
            e
            async for e in _session(tmp_path, provider).run("search")
            if isinstance(e, ToolResultReady)
        ]
        assert [(e.summary, e.exit_code, e.is_error) for e in results] == [("No matches", 1, False)]

    anyio.run(run)
