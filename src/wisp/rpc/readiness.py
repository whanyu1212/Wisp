"""Event-driven startup for scripts with a dedicated JSONL RPC connection."""

from __future__ import annotations

import math
from collections.abc import Awaitable, Callable
from uuid import uuid4

import anyio

from wisp.events import (
    McpStatusUpdated,
    RpcCommandFinished,
    RpcMcpStatusReported,
    RpcMcpStatusSnapshot,
    WispEvent,
)
from wisp.rpc.commands import GetMcpStatusCommand


async def wait_for_mcp_startup(
    send: Callable[[GetMcpStatusCommand], Awaitable[None]],
    receive: Callable[[], Awaitable[WispEvent]],
    *,
    timeout: float = 30,
) -> RpcMcpStatusSnapshot:
    """Wait for startup to settle on a fresh, exclusively owned RPC connection.

    Call after handshake and before sending other commands. This consumes unrelated
    startup events, so log or route them in the reader if needed. Disconnected and
    unavailable servers count as settled. The host still decides whether it is idle.

    Args:
        send: Write and flush the typed status request.
        receive: Read the next decoded live event, raising EOFError on closure.
        timeout: Total seconds for the request, response and any startup update.

    Returns:
        The settled server snapshot. No mutation is sent.

    Raises:
        ValueError: If the deadline is not finite and positive.
        TimeoutError: If startup does not settle before the deadline.
        RuntimeError: If the status command fails or has no matching snapshot.
        EOFError: If the connection closes early.
    """
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("A finite positive startup timeout is required")
    command_id = f"startup-{uuid4().hex}"
    reply: RpcMcpStatusSnapshot | None = None
    update: RpcMcpStatusSnapshot | None = None
    finished = False
    with anyio.fail_after(timeout):
        await send(GetMcpStatusCommand(id=command_id))
        while True:
            await anyio.lowlevel.checkpoint()
            event = await receive()
            if isinstance(event, McpStatusUpdated):
                # An unsolicited completion can race an older connecting snapshot.
                update = event.status
            elif isinstance(event, RpcMcpStatusReported) and event.command_id == command_id:
                reply = event.status
            elif isinstance(event, RpcCommandFinished) and event.command_id == command_id:
                if not event.ok or event.command_type != "get_mcp_status" or reply is None:
                    raise RuntimeError("RPC startup status did not complete successfully")
                finished = True
            status = update or reply
            if (
                finished
                and status is not None
                and all(server.status != "connecting" for server in status.servers)
            ):
                return status
