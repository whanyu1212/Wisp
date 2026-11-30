"""JSONL stdin transport for the RPC frontend."""

from __future__ import annotations

import os
import select
import stat
from collections.abc import Awaitable, Callable
from functools import partial
from queue import Empty, Queue
from threading import Thread
from typing import TYPE_CHECKING, Generic, Protocol, TextIO, TypeVar, cast

import anyio
from anyio.streams.memory import MemoryObjectSendStream
from pydantic import ValidationError
from typing_extensions import TypeAliasType

from wisp.rpc.framing import RpcFrameError, decode_rpc_object, pop_rpc_frame
from wisp.rpc.protocol import (
    MAX_HANDSHAKE_FRAME_BYTES,
    MAX_LIVE_RPC_FRAME_BYTES,
    RpcHandshakeAccepted,
    RpcHandshakeRejected,
    RpcHandshakeRequestAdapter,
    RpcHandshakeResponse,
    RpcTransportLimits,
    negotiate_rpc_handshake,
)

if TYPE_CHECKING:
    from wisp.events import WispEvent
    from wisp.rpc.commands import ParsedRpcCommand

TControlEvent = TypeVar("TControlEvent")

_STDIN_READ_CHUNK_SIZE = 64 * 1024
_STDIN_THREAD_POLL_INTERVAL = 0.01
# Let the reader thread run at most 1 MiB of raw chunks ahead of async parsing:
# deep enough that a large frame is not paced by the poll interval, and bounded
# so the thread cannot grow memory while the coordinator is backpressured.
_STDIN_THREAD_QUEUE_SIZE = 16
_MAX_RPC_TRANSPORT_ERROR_CHARS = 1_000


RpcEventWriter = TypeAliasType("RpcEventWriter", Callable[["WispEvent"], None])
QueueFactory = TypeAliasType("QueueFactory", Callable[[int], Queue[bytes | Exception]])
ThreadFactory = TypeAliasType("ThreadFactory", Callable[..., Thread])
WaitReadable = TypeAliasType("WaitReadable", Callable[[int], Awaitable[None]])
ReadFd = TypeAliasType("ReadFd", Callable[[int, int], bytes])


class RpcTextInput(Protocol):
    def fileno(self) -> int: ...

    def readline(self, size: int = -1) -> str | bytes: ...


async def read_rpc_stdin_handshake(
    stdin: RpcTextInput,
    *,
    backend_package_version: str,
    supported_capabilities: tuple[str, ...],
    limits: RpcTransportLimits,
    write_response: Callable[[RpcHandshakeResponse], None],
    read_fd: ReadFd = os.read,
) -> RpcHandshakeAccepted | None:
    """Read and answer the mandatory first external RPC frame.

    Args:
        stdin (RpcTextInput): Binary stdin, or a line source without a file descriptor.
        backend_package_version (str): Wisp release reported to the frontend.
        supported_capabilities (tuple[str, ...]): Capabilities this backend offers.
        limits (RpcTransportLimits): Frame limits advertised on acceptance.
        write_response (Callable[[RpcHandshakeResponse], None]): Writes the response frame.
        read_fd (ReadFd): Reads bytes from a file descriptor.

    Returns:
        RpcHandshakeAccepted | None: The accepted handshake, or None when stdin closed
            before a handshake or the handshake was rejected.
    """

    raw_line = await anyio.to_thread.run_sync(partial(_read_handshake_line, stdin, read_fd))
    if raw_line in {"", b""}:
        return None
    encoded_line = raw_line.encode("utf-8") if isinstance(raw_line, str) else raw_line
    response: RpcHandshakeResponse
    try:
        if not encoded_line.endswith(b"\n"):
            raise RpcFrameError("RPC handshake frame is incomplete")
        frame = encoded_line[:-1]
        if frame.endswith(b"\r"):
            frame = frame[:-1]
        payload = decode_rpc_object(frame, max_frame_bytes=MAX_HANDSHAKE_FRAME_BYTES)
        if "type" not in payload:
            raise RpcFrameError("RPC handshake frame is missing its type discriminator")
        request = RpcHandshakeRequestAdapter.validate_json(frame)
    except (RpcFrameError, ValidationError, ValueError):
        response = RpcHandshakeRejected(
            code="invalid_handshake",
            message="The first RPC frame is not a valid handshake request.",
            backend_package_version=backend_package_version,
        )
    else:
        response = negotiate_rpc_handshake(
            request,
            backend_package_version=backend_package_version,
            supported_capabilities=supported_capabilities,
            limits=limits,
        )
    write_response(response)
    return response if isinstance(response, RpcHandshakeAccepted) else None


def _read_handshake_line(stdin: RpcTextInput, read_fd: ReadFd) -> str | bytes:
    """Read the handshake line without buffering any byte after its newline.

    Commands that follow are read from the same file descriptor. A stream buffer
    that prefetched them would hide them from that reader, so the line is read
    from the descriptor one byte at a time, waiting while a non-blocking
    descriptor has no data yet. Sources without a descriptor are read by line.
    """

    limit = MAX_HANDSHAKE_FRAME_BYTES + 2
    try:
        fd = stdin.fileno()
    except (AttributeError, OSError, ValueError):
        return stdin.readline(limit)
    line = bytearray()
    while len(line) < limit:
        try:
            byte = read_fd(fd, 1)
        except BlockingIOError:
            select.select([fd], [], [])
            continue
        if not byte:
            break
        line += byte
        if byte == b"\n":
            break
    return bytes(line)


class RpcStdinTransport(Generic[TControlEvent]):
    """Read JSONL commands without owning coordinator or agent behavior."""

    def __init__(
        self,
        *,
        stdin: RpcTextInput,
        write_event: RpcEventWriter,
        input_command_factory: Callable[[ParsedRpcCommand], TControlEvent],
        input_closed_factory: Callable[[], TControlEvent],
        queue_factory: QueueFactory = lambda maxsize: Queue(maxsize=maxsize),
        thread_factory: ThreadFactory = Thread,
        wait_readable: WaitReadable = anyio.wait_readable,
        read_fd: ReadFd = os.read,
        needs_thread_reader: Callable[[int], bool] | None = None,
        read_chunk_size: int = _STDIN_READ_CHUNK_SIZE,
        thread_poll_interval: float = _STDIN_THREAD_POLL_INTERVAL,
        thread_queue_size: int = _STDIN_THREAD_QUEUE_SIZE,
        max_error_chars: int = _MAX_RPC_TRANSPORT_ERROR_CHARS,
        max_frame_bytes: int = MAX_LIVE_RPC_FRAME_BYTES,
    ) -> None:
        self._stdin = stdin
        self._write_event = write_event
        self._input_command_factory = input_command_factory
        self._input_closed_factory = input_closed_factory
        self._queue_factory = queue_factory
        self._thread_factory = thread_factory
        self._wait_readable = wait_readable
        self._read_fd = read_fd
        self._needs_thread_reader = needs_thread_reader or rpc_stdin_needs_thread_reader
        self._read_chunk_size = read_chunk_size
        self._thread_poll_interval = thread_poll_interval
        self._thread_queue_size = thread_queue_size
        self._max_error_chars = max_error_chars
        self._max_frame_bytes = max_frame_bytes

    async def read(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        stop_reader: anyio.Event,
    ) -> None:
        """Select a platform-appropriate stdin reader and publish control events."""

        async with send:
            try:
                fd = self._stdin.fileno()
                stdin_mode = os.fstat(fd).st_mode
            except (AttributeError, OSError, ValueError):
                await self.read_text(send, stop_reader)
                return
            if stat.S_ISREG(stdin_mode):
                await self.read_text(send, stop_reader)
                return
            if self._needs_thread_reader(stdin_mode):
                await self.read_thread(send, stop_reader, fd)
                return
            await self.read_fd(send, stop_reader, fd)

    async def read_text(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        stop_reader: anyio.Event,
    ) -> None:
        while not stop_reader.is_set():
            try:
                raw_line = await anyio.to_thread.run_sync(self._readline)
            except Exception as exc:  # noqa: BLE001 - source failures become RPC errors
                await self._report_failure(send, exc)
                return
            if raw_line in {"", b""}:
                await self._send_closed(send)
                return
            if not await self._accept_readline_result(send, raw_line):
                return

    async def read_thread(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        stop_reader: anyio.Event,
        fd: int,
    ) -> None:
        """Read descriptor chunks on a daemon thread where stdin cannot be polled.

        The thread reads the descriptor directly rather than through a stream
        buffer. It is never joined, and a daemon thread blocked inside a buffered
        stream read would still hold that stream's lock when the interpreter
        finalizes, which aborts the process.
        """

        chunks = self._queue_factory(self._thread_queue_size)

        def read_chunks() -> None:
            try:
                while True:
                    chunk = self._read_fd(fd, self._read_chunk_size)
                    chunks.put(chunk)
                    if chunk == b"":
                        return
            except Exception as exc:  # noqa: BLE001 - forwarded to the async reader
                chunks.put(exc)

        self._thread_factory(
            target=read_chunks,
            name="wisp-rpc-stdin-reader",
            daemon=True,
        ).start()
        buffer = bytearray()
        while not stop_reader.is_set():
            try:
                item = chunks.get_nowait()
            except Empty:
                await anyio.sleep(self._thread_poll_interval)
                continue
            if isinstance(item, Exception):
                await self._report_failure(send, item)
                return
            if not await self._accept_chunk(send, buffer, item):
                return

    async def read_fd(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        stop_reader: anyio.Event,
        fd: int,
    ) -> None:
        buffer = bytearray()
        while not stop_reader.is_set():
            try:
                await self._wait_readable(fd)
                if stop_reader.is_set():
                    return
                chunk = self._read_fd(fd, self._read_chunk_size)
            except BlockingIOError:
                continue
            except Exception as exc:  # noqa: BLE001 - source failures become RPC errors
                await self._report_failure(send, exc)
                return
            if not await self._accept_chunk(send, buffer, chunk):
                return

    async def _accept_chunk(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        buffer: bytearray,
        chunk: bytes,
    ) -> bool:
        """Publish every complete frame in ``buffer`` after appending ``chunk``.

        Args:
            send (MemoryObjectSendStream[TControlEvent]): Receives parsed commands and
                the closing event.
            buffer (bytearray): Bytes read but not yet framed; updated in place.
            chunk (bytes): Bytes just read; empty at end of stream.

        Returns:
            bool: False once the input is closed, at end of stream or on a frame
                error, so the caller stops reading.
        """

        if chunk == b"":
            if buffer:
                self._write_error("RPC stream ended with an incomplete frame")
            await self._send_closed(send)
            return False
        buffer.extend(chunk)
        while True:
            try:
                frame = pop_rpc_frame(buffer, max_frame_bytes=self._max_frame_bytes)
            except RpcFrameError as exc:
                self._write_error(str(exc))
                await self._send_closed(send)
                return False
            if frame is None:
                return True
            if not await self.send_line(send, frame):
                return False

    async def send_line(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        raw_line: str | bytes,
    ) -> bool:
        frame = raw_line.encode("utf-8") if isinstance(raw_line, str) else raw_line
        if frame.endswith(b"\n"):
            frame = frame[:-1]
        if frame.endswith(b"\r"):
            frame = frame[:-1]
        if len(frame) > self._max_frame_bytes:
            self._write_error(f"RPC frame exceeds the {self._max_frame_bytes}-byte limit")
            await self._send_closed(send)
            return False
        command = self.parse_command(frame)
        if command is not None:
            await send.send(self._input_command_factory(command))
        return True

    async def _accept_readline_result(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        raw_line: str | bytes,
    ) -> bool:
        complete = (
            raw_line.endswith("\n") if isinstance(raw_line, str) else raw_line.endswith(b"\n")
        )
        if not complete:
            frame = raw_line.encode("utf-8") if isinstance(raw_line, str) else raw_line
            message = (
                f"RPC frame exceeds the {self._max_frame_bytes}-byte limit"
                if len(frame) > self._max_frame_bytes
                else "RPC stream ended with an incomplete frame"
            )
            self._write_error(message)
            await self._send_closed(send)
            return False
        return await self.send_line(send, raw_line)

    def parse_command(self, frame: bytes) -> ParsedRpcCommand | None:
        from wisp.rpc.commands import ParsedRpcCommand, RpcCommandAdapter

        try:
            payload = decode_rpc_object(frame, max_frame_bytes=self._max_frame_bytes)
        except RpcFrameError as exc:
            self._write_error(str(exc))
            return None
        try:
            command = RpcCommandAdapter.validate_json(frame)
        except ValidationError as exc:
            command_type = payload.get("type")
            unknown_discriminator = isinstance(command_type, str) and any(
                error["type"] == "union_tag_invalid"
                for error in exc.errors(include_input=False, include_url=False)
            )
            if unknown_discriminator:
                return ParsedRpcCommand.from_unknown(payload)
            self._write_error("RPC command does not match the negotiated schema")
            return None
        return ParsedRpcCommand.from_known(command, payload=payload)

    async def _report_failure(
        self,
        send: MemoryObjectSendStream[TControlEvent],
        exc: Exception,
    ) -> None:
        prefix = "Failed to read RPC stdin: "
        detail = str(exc) or type(exc).__name__
        max_detail_chars = max(0, self._max_error_chars - len(prefix))
        if len(detail) > max_detail_chars:
            detail = detail[:max_detail_chars]
        self._write_error(f"{prefix}{detail}")
        await self._send_closed(send)

    def _write_error(self, message: str) -> None:
        from wisp.events import ErrorEvent

        self._write_event(ErrorEvent(message=message))

    async def _send_closed(self, send: MemoryObjectSendStream[TControlEvent]) -> None:
        await send.send(self._input_closed_factory())

    def _readline(self) -> str | bytes:
        return self._stdin.readline(self._max_frame_bytes + 2)


def rpc_stdin_needs_thread_reader(stdin_mode: int) -> bool:
    return os.name != "posix" and not stat.S_ISREG(stdin_mode)


def decode_rpc_stdin_line(raw_line: bytes | bytearray) -> str:
    return bytes(raw_line).decode("utf-8")


def text_input(stdin: TextIO) -> RpcTextInput:
    """Narrow a standard text stream to the transport's input protocol."""

    return cast(RpcTextInput, stdin)


__all__ = ["RpcStdinTransport"]
