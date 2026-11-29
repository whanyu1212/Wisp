"""Tests for the minimal subprocess JSONL RPC transport used by evals."""

from __future__ import annotations

import sys
from pathlib import Path
from typing import cast

import anyio
import pytest
from anyio.abc import Process
from pytest import MonkeyPatch

from evals.tool_use import rpc_transport as rpc_transport_module
from evals.tool_use.rpc_transport import (
    JsonlSubprocessRpcTransport,
    RpcHandshakeError,
    RpcProtocolError,
)
from wisp import __version__
from wisp.events import RpcCommandFinished, RpcCommandStarted
from wisp.rpc.commands import ShutdownCommand
from wisp.rpc.protocol import RpcHandshakeRequest


def _fake_backend(script: str, *, backend_version: str = __version__) -> str:
    """Prefix a scripted RPC backend with the package version it reports."""

    return f"BACKEND_VERSION = {backend_version!r}\n{script}"


_ACCEPTING_BACKEND = """
import json
import sys
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": BACKEND_VERSION,
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)
sys.stdin.read()
"""


def test_handshake_times_out_while_writing(monkeypatch: MonkeyPatch) -> None:
    class BlockingSendStream:
        async def send(self, _item: bytes) -> None:
            await anyio.sleep_forever()

    class BlockingProcess:
        stdin = BlockingSendStream()
        stdout = object()

    async def run() -> None:
        request = RpcHandshakeRequest(
            frontend_name="fixture",
            frontend_version="0.1.0",
            supported_capabilities=(),
            required_capabilities=(),
        )
        transport = JsonlSubprocessRpcTransport(
            cast(Process, BlockingProcess()),
            request,
        )
        monkeypatch.setattr(rpc_transport_module, "_SUBPROCESS_HANDSHAKE_TIMEOUT_SECONDS", 0.01)

        with anyio.fail_after(1):
            with pytest.raises(RpcHandshakeError, match="did not complete handshake in time"):
                await transport._perform_handshake()

    anyio.run(run)


@pytest.mark.process
def test_round_trips_events(tmp_path: Path) -> None:
    async def run() -> None:
        script = """
import json
import sys
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": BACKEND_VERSION,
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)
command = json.loads(sys.stdin.readline())
started = {
    "type": "rpc.command.started",
    "command_id": command["id"],
    "command_type": command["type"],
}
finished = {
    "type": "rpc.command.finished",
    "command_id": command["id"],
    "command_type": command["type"],
    "ok": True,
}
print(json.dumps(started), flush=True)
print(json.dumps(finished), flush=True)
"""
        transport = await JsonlSubprocessRpcTransport.start(
            [sys.executable, "-c", _fake_backend(script)],
            cwd=tmp_path,
        )
        await transport.send(ShutdownCommand(id="shutdown-1"))
        events = [event async for event in transport.events()]
        await transport.close()

        assert [event.type for event in events] == [
            "rpc.command.started",
            "rpc.command.finished",
        ]
        assert isinstance(events[0], RpcCommandStarted)
        assert isinstance(events[1], RpcCommandFinished)
        assert events[0].command_id == "shutdown-1"
        assert events[1].ok is True

    anyio.run(run)


@pytest.mark.process
def test_rejects_versioned_event_frame(tmp_path: Path) -> None:
    """A per-event schema_version is a pre-v9 wire shape and must fail closed."""

    async def run() -> None:
        script = """
import json
import sys
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": BACKEND_VERSION,
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)
print(json.dumps({
    "schema_version": 6,
    "type": "rpc.command.started",
    "command_id": "command-1",
    "command_type": "prompt",
}), flush=True)
"""
        transport = await JsonlSubprocessRpcTransport.start(
            [sys.executable, "-c", _fake_backend(script)],
            cwd=tmp_path,
        )
        with pytest.raises(RpcProtocolError, match="invalid RPC event"):
            await anext(transport.events())
        await transport.close()

    anyio.run(run)


@pytest.mark.process
def test_rejects_empty_event_frame(tmp_path: Path) -> None:
    async def run() -> None:
        script = """
import json
import sys
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": BACKEND_VERSION,
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)
print("", flush=True)
"""
        transport = await JsonlSubprocessRpcTransport.start(
            [sys.executable, "-c", _fake_backend(script)],
            cwd=tmp_path,
        )
        with pytest.raises(RpcProtocolError, match="empty RPC event frame"):
            await anext(transport.events())
        await transport.close()

    anyio.run(run)


@pytest.mark.process
def test_rejects_different_backend_release(tmp_path: Path) -> None:
    """Another release may decode events differently and must fail at connect time."""

    async def run() -> None:
        marker = tmp_path / "exited"
        script = _fake_backend(
            _ACCEPTING_BACKEND + f"open({str(marker)!r}, 'w').close()\n",
            backend_version="0.0.1",
        )
        with anyio.fail_after(10):
            with pytest.raises(RpcHandshakeError, match="'0.0.1' does not match") as error:
                await JsonlSubprocessRpcTransport.start([sys.executable, "-c", script])
        assert error.value.code == "backend_version_mismatch"
        assert __version__ in str(error.value)
        assert marker.exists()

    anyio.run(run)


@pytest.mark.process
def test_can_opt_out_of_backend_release_check() -> None:
    async def run() -> None:
        script = _fake_backend(_ACCEPTING_BACKEND, backend_version="0.0.1")
        with anyio.fail_after(10):
            transport = await JsonlSubprocessRpcTransport.start(
                [sys.executable, "-c", script],
                expected_backend_version=None,
            )
            await transport.close()

    anyio.run(run)


@pytest.mark.process
def test_surfaces_handshake_rejection(tmp_path: Path) -> None:
    async def run() -> None:
        script = """
import json
import sys
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.rejected",
    "code": "unsupported_capability",
    "message": "A required frontend capability is unavailable.",
    "backend_package_version": BACKEND_VERSION,
}), flush=True)
"""
        with pytest.raises(RpcHandshakeError, match="capability is unavailable") as error:
            await JsonlSubprocessRpcTransport.start(
                [sys.executable, "-c", _fake_backend(script)],
                cwd=tmp_path,
            )
        assert error.value.code == "unsupported_capability"

    anyio.run(run)


@pytest.mark.process
@pytest.mark.skipif(sys.platform == "win32", reason="POSIX signal behavior")
def test_kills_sigterm_resistant_child(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    async def run() -> None:
        script = """
import json
import signal
import sys
import time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": BACKEND_VERSION,
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)
sys.stdin.read()
time.sleep(60)
"""
        monkeypatch.setattr(rpc_transport_module, "_SUBPROCESS_CLOSE_TIMEOUT_SECONDS", 0.05)
        transport = await JsonlSubprocessRpcTransport.start(
            [sys.executable, "-c", _fake_backend(script)],
            cwd=tmp_path,
        )
        with anyio.fail_after(1):
            await transport.close()
        assert transport._process.returncode is not None
        await transport.close()

    anyio.run(run)


@pytest.mark.process
def test_does_not_block_on_stderr(tmp_path: Path) -> None:
    async def run() -> None:
        script = """
import json
import sys
sys.stderr.write("x" * 200000)
sys.stderr.flush()
json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": BACKEND_VERSION,
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)
command = json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.command.finished",
    "command_id": command["id"],
    "command_type": command["type"],
    "ok": True,
}), flush=True)
"""
        transport = await JsonlSubprocessRpcTransport.start(
            [sys.executable, "-c", _fake_backend(script)],
            cwd=tmp_path,
        )
        await transport.send(ShutdownCommand(id="shutdown-1"))
        with anyio.fail_after(5):
            events = [event async for event in transport.events()]
        await transport.close()

        assert [event.type for event in events] == ["rpc.command.finished"]
        assert isinstance(events[0], RpcCommandFinished)
        assert events[0].command_id == "shutdown-1"
        assert events[0].ok is True

    anyio.run(run)
