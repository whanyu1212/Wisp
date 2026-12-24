"""Shutdown while the RPC host is refreshing the context footer."""

from __future__ import annotations

import signal
from collections.abc import AsyncIterator
from pathlib import Path

import anyio
import pytest

from tests.cli.rpc_mode_support import runtime_with_provider
from tests.rpc.coordinator_support import input_command
from wisp.cli import rpc
from wisp.coding.session import CodingSession
from wisp.config.runtime import WispConfig
from wisp.events import RpcCommandFinished, WispEvent
from wisp.providers.fake import FakeProvider
from wisp.rpc.coordinator import _RpcControlEvent


@pytest.mark.parametrize("terminate", [False, True], ids=["shutdown", "signal"])
def test_shutdown_during_stats(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, terminate: bool
) -> None:
    async def scenario() -> None:
        started = anyio.Event()
        events: list[WispEvent] = []

        async def blocked_stats(*args: object) -> None:
            started.set()
            await anyio.sleep_forever()

        async def commands(
            send: anyio.streams.memory.MemoryObjectSendStream[_RpcControlEvent],
            *_: object,
        ) -> None:
            async with send:
                await send.send(input_command({"id": "stats", "type": "get_session_stats"}))
                await started.wait()
                if not terminate:
                    await send.send(input_command({"id": "bye", "type": "shutdown"}))
                await anyio.sleep_forever()

        async def signals() -> AsyncIterator[int]:
            await started.wait()
            yield signal.SIGTERM

        monkeypatch.setattr(CodingSession, "get_session_stats", blocked_stats)
        monkeypatch.setattr(rpc, "_read_rpc_stdin", commands)
        monkeypatch.setattr(rpc, "_write_json_event", events.append)
        runtime = await runtime_with_provider(FakeProvider())
        try:
            with anyio.fail_after(3):
                await rpc._run_rpc_with_runtime(
                    WispConfig(provider="fake", session_dir=tmp_path / "sessions"),
                    runtime,
                    cwd=tmp_path,
                    startup_trusted=True,
                    shutdown_signals=signals() if terminate else None,
                )
        finally:
            await runtime.aclose()

        finished = [e for e in events if isinstance(e, RpcCommandFinished)]
        expected = [("stats", False)]
        if not terminate:
            expected.append(("bye", True))
        assert [(e.command_id, e.ok) for e in finished] == expected
        assert finished[0].error == "RPC get_session_stats command cancelled"
        assert not any(e.type == "session.stats" for e in events)

    anyio.run(scenario)
