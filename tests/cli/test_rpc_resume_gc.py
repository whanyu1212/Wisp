"""Collection scheduling in the dedicated CLI backend for large resumes."""

from __future__ import annotations

import gc
import sys
import weakref
from collections.abc import Iterator, Sequence
from contextlib import AsyncExitStack
from pathlib import Path

import anyio
import pytest

from tests.cli.rpc_mode_support import create_two_turn_session
from tests.support.cli import CliRunner
from wisp.agent.harness import AgentHarness
from wisp.cli import app, rpc
from wisp.messages import Message
from wisp.sessions.jsonl import JsonlSession, SessionRunSnapshot

pytestmark = pytest.mark.skipif(sys.implementation.name != "cpython", reason="CPython GC policy")


@pytest.fixture
def default_gc() -> Iterator[tuple[int, int, int]]:
    thresholds = gc.get_threshold()
    enabled = gc.isenabled()
    gc.enable()
    gc.set_threshold(700, 10, 10)
    try:
        yield gc.get_threshold()
    finally:
        gc.set_threshold(*thresholds)
        if enabled:
            gc.enable()
        else:
            gc.disable()


@pytest.mark.parametrize("shutdown", [False, True], ids=["eof", "shutdown"])
def test_rpc_releases_resumed_session_before_cyclic_gc(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, shutdown: bool
) -> None:
    saved = create_two_turn_session(tmp_path)
    sessions: list[weakref.ReferenceType[JsonlSession]] = []
    messages: list[weakref.ReferenceType[Message]] = []
    read = JsonlSession.read_run_snapshot

    def observe(session: JsonlSession) -> SessionRunSnapshot:
        snapshot = read(session)
        sessions.append(weakref.ref(session))
        messages.append(weakref.ref(snapshot.replay.messages[0]))
        return snapshot

    monkeypatch.setattr(JsonlSession, "read_run_snapshot", observe)
    commands = '{"id":"ask","type":"prompt","prompt":"next"}\n'
    if shutdown:
        commands += '{"id":"bye","type":"shutdown"}\n'
    enabled = gc.isenabled()
    gc.disable()
    try:
        result = CliRunner().invoke(
            app,
            ["--mode", "rpc", "--session-dir", str(tmp_path), "--continue"],
            input=commands,
            env={"WISP_PROVIDER": "fake", "WISP_TRUST": "1"},
        )
        assert result.exit_code == 0, result.output
        assert sessions and all(ref() is None for ref in sessions)
        assert messages and all(ref() is None for ref in messages)
    finally:
        if enabled:
            gc.enable()
    assert [m.content for m in saved.read_messages() if m.role == "user"] == [
        "first",
        "second",
        "next",
    ]


@pytest.mark.parametrize("latest", [False, True])
def test_large_resume_spaces_full_collections_through_prompt(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, default_gc: tuple[int, int, int], latest: bool
) -> None:
    session = create_two_turn_session(tmp_path)
    monkeypatch.setattr(rpc, "_LARGE_SESSION_BYTES", session.path.stat().st_size)
    observed: list[tuple[str, bool, tuple[int, int, int]]] = []
    snapshot = JsonlSession.read_run_snapshot
    replace = AgentHarness.replace_messages

    def read(session: JsonlSession) -> SessionRunSnapshot:
        observed.append(("snapshot", gc.isenabled(), gc.get_threshold()))
        return snapshot(session)

    def install(harness: AgentHarness, messages: Sequence[Message]) -> None:
        observed.append(("install", gc.isenabled(), gc.get_threshold()))
        return replace(harness, messages)

    monkeypatch.setattr(JsonlSession, "read_run_snapshot", read)
    monkeypatch.setattr(AgentHarness, "replace_messages", install)
    result = CliRunner().invoke(
        app,
        [
            "--mode",
            "rpc",
            "--session-dir",
            str(tmp_path),
            *(["--continue"] if latest else ["--resume", session.session_id]),
        ],
        input='{"id":"test","type":"prompt","prompt":"hello"}\n',
        env={"WISP_PROVIDER": "fake", "WISP_TRUST": "1"},
    )
    assert result.exit_code == 0, result.output
    assert {stage for stage, _, _ in observed} == {"snapshot", "install"}
    for _, enabled, (young, middle, old) in observed:
        assert enabled
        assert (young, middle) == default_gc[:2]
        assert old > default_gc[2]
    assert gc.isenabled()
    assert gc.get_threshold() == default_gc


@pytest.mark.parametrize("case", ["small", "missing", "disabled", "custom"])
def test_preserves_collection_policy(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, default_gc: tuple[int, int, int], case: str
) -> None:
    path = tmp_path / "session.jsonl"
    if case != "missing":
        path.write_bytes(b"{}")
    monkeypatch.setattr(rpc, "_LARGE_SESSION_BYTES", 3 if case == "small" else 2)
    if case == "disabled":
        gc.disable()
    elif case == "custom":
        gc.set_threshold(800, 10, 10)
    before = gc.get_threshold(), gc.isenabled()

    async def run() -> None:
        async with AsyncExitStack() as cleanup:
            await rpc._tune_resume_gc(path, cleanup)
            assert (gc.get_threshold(), gc.isenabled()) == before

    anyio.run(run)
    assert (gc.get_threshold(), gc.isenabled()) == before


@pytest.mark.parametrize("exit_mode", ["cancel", "error", "override"])
def test_resume_gc_cleanup(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    default_gc: tuple[int, int, int],
    exit_mode: str,
) -> None:
    path = tmp_path / "session.jsonl"
    path.touch()
    monkeypatch.setattr(rpc, "_LARGE_SESSION_BYTES", 0)
    custom = (900, 11, 12)

    async def run() -> None:
        with anyio.CancelScope() as scope:
            async with AsyncExitStack() as cleanup:
                await rpc._tune_resume_gc(path, cleanup)
                assert gc.get_threshold() != default_gc
                if exit_mode == "cancel":
                    scope.cancel()
                    await anyio.lowlevel.checkpoint()
                elif exit_mode == "error":
                    raise ValueError("replay failed")
                else:
                    gc.set_threshold(*custom)

    if exit_mode == "error":
        with pytest.raises(ValueError, match="replay failed"):
            anyio.run(run)
    else:
        anyio.run(run)
    assert gc.get_threshold() == (custom if exit_mode == "override" else default_gc)
