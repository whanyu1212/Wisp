"""Single-client RPC startup without sleeps or speculative mutations."""

import anyio
import pytest

from wisp.events import (
    McpStatusUpdated,
    RpcCommandFinished,
    RpcMcpServerSnapshot,
    RpcMcpStatusReported,
    RpcMcpStatusSnapshot,
    WispEvent,
)
from wisp.rpc.commands import GetMcpStatusCommand
from wisp.tools.shell.diagnostics import command_exit_hint

_CONNECTING = RpcMcpStatusSnapshot(
    servers=(RpcMcpServerSnapshot(name="docs", status="connecting"),)
)
_SETTLED = RpcMcpStatusSnapshot(servers=(RpcMcpServerSnapshot(name="docs", status="disconnected"),))


@pytest.mark.parametrize(
    "order",
    [
        "already",
        "update_first",
        "during",
        "after",
        "empty",
        "rejected",
        "eof",
        "missing",
        "timeout",
    ],
)
def test_startup_requires_correlated_snapshot_and_success(order: str) -> None:
    from wisp.rpc.readiness import wait_for_mcp_startup

    async def run() -> None:
        events: list[WispEvent] = []
        sent: list[GetMcpStatusCommand] = []

        async def send(command: GetMcpStatusCommand) -> None:
            sent.append(command)
            assert command.id
            snapshot = (
                _SETTLED
                if order == "already"
                else RpcMcpStatusSnapshot()
                if order == "empty"
                else _CONNECTING
            )
            reply = RpcMcpStatusReported(command_id=command.id, status=snapshot)
            update = McpStatusUpdated(status=_SETTLED)
            done = RpcCommandFinished(
                command_id=command.id, command_type="get_mcp_status", ok=order != "rejected"
            )
            events.extend(
                [
                    RpcMcpStatusReported(command_id="other", status=_SETTLED),
                    done.model_copy(update={"command_id": "other"}),
                ]
            )
            if order == "update_first":
                events.append(update)
            if order != "missing":
                events.append(reply)
            if order == "during":
                events.append(update)
            events.append(done)
            if order == "after":
                events.append(update)

        async def receive() -> WispEvent:
            if not events:
                if order == "timeout":
                    await anyio.sleep_forever()
                raise EOFError
            return events.pop(0)

        if order in {"rejected", "missing"}:
            with pytest.raises(RuntimeError):
                await wait_for_mcp_startup(send, receive)
        elif order == "eof":
            with pytest.raises(EOFError):
                await wait_for_mcp_startup(send, receive)
        elif order == "timeout":
            with pytest.raises(TimeoutError):
                await wait_for_mcp_startup(send, receive, timeout=0.05)
        else:
            status = await wait_for_mcp_startup(send, receive)
            assert status == (_SETTLED if order != "empty" else RpcMcpStatusSnapshot())
            assert not events
        assert len(sent) == 1 and sent[0].type == "get_mcp_status"

    anyio.run(run)


def test_busy_advice_does_not_assume_startup() -> None:
    frames = (
        "printf '%s\\n' '"
        '{"type":"rpc.handshake.request","frontend_name":"settings","frontend_version":"1",'
        '"supported_capabilities":[],"required_capabilities":[]}'
        "' '"
        '{"type":"update_settings","id":"change","web_search":true}'
        "' | wisp --mode rpc"
    )
    command = (
        frames
        + """ | python3 -c 'import json,sys
for line in sys.stdin:
    event=json.loads(line)
    if event.get("command_id")=="change" and event.get("ok") is False:
        sys.exit(event["error"])'"""
    )
    error = "Settings updates are idle-only; wait for active work to finish"
    hint = command_exit_hint(command, 1, "", error)
    assert command_exit_hint(frames, 1, "", error) is None
    assert hint and "get_mcp_status" in hint and "active work" in hint
    assert command_exit_hint("cat log", 1, error, "") is None
    assert command_exit_hint(command, 0, error, "") is None
