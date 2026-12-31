"""Runtime-owned MCP connections and tool discovery."""

from __future__ import annotations

import asyncio
import os
import re
import ssl
from contextlib import AsyncExitStack, suppress
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, TypeVar, cast

import anyio
import httpx2
from mcp.client import Client
from mcp.client.stdio import StdioServerParameters
from mcp.types import Tool as McpToolDefinition
from typing_extensions import TypeAliasType

from wisp.mcp.config import (
    HeaderUnavailable,
    McpServerConfig,
    is_tool_safety_name,
    resolve_headers,
)
from wisp.mcp.credentials import McpTokenStore, uses_header_authorization
from wisp.mcp.http_transport import bounded_http_client
from wisp.mcp.oauth import McpLoginRequired, stored_oauth
from wisp.mcp.tool import adapt_mcp_tool
from wisp.mcp.transport import bounded_stdio_client
from wisp.runtime.api import ExtensionAPI
from wisp.tools.base import Tool, ToolExecutionMetadata

E = TypeVar("E", bound=BaseException)

_STARTUP_RETRY_DELAY_SECONDS = 0.25
MAX_MCP_DISCOVERY_PAGES = 64
MAX_MCP_TOOL_DEFINITION_BYTES_PER_SERVER = 1_048_576
MAX_MCP_TOOLS = 256
MAX_MCP_TOOL_DEFINITION_BYTES = 4_194_304

McpDiagnosticCode = TypeAliasType(
    "McpDiagnosticCode",
    Literal[
        "missing-environment",
        "invalid-header",
        "login-required",
        "missing-executable",
        "not-executable",
        "unavailable",
        "timeout",
        "discovery-timeout",
        "connection-error",
        "discovery-connection-error",
        "discovery-failed",
        "invalid-discovery",
        "invalid-tool",
        "resource-limit",
        "name-collision",
    ],
)


@dataclass(frozen=True, slots=True)
class McpStartupDiagnostic:
    """One sanitized MCP startup problem safe for frontend delivery."""

    server_name: str
    code: McpDiagnosticCode
    retried: bool = False
    candidate_directory: str | None = None

    @property
    def message(self) -> str:
        reasons: dict[McpDiagnosticCode, str] = {
            "missing-environment": "a configured environment variable is unavailable",
            "invalid-header": "a header value is empty or has invalid characters or spacing",
            "login-required": (f"sign in with `wisp mcp login {self.server_name}` or /mcp"),
            "missing-executable": "executable not found, check command and PATH",
            "not-executable": "permission denied launching the server",
            "unavailable": "connection or initialization failed",
            "timeout": "connection or initialization timed out",
            "discovery-timeout": "tool discovery timed out",
            "connection-error": "connection failed",
            "discovery-connection-error": "connection failed during tool discovery",
            "discovery-failed": "tool discovery failed",
            "invalid-discovery": "the server returned an invalid tool catalog",
            "invalid-tool": "the server returned an invalid tool definition",
            "resource-limit": "the discovered tool catalog exceeded Wisp's limits",
            "name-collision": "a discovered tool name conflicts with another tool",
        }
        suffix = " (retried once)" if self.retried else ""
        return f"MCP server {self.server_name} is unavailable: {reasons[self.code]}{suffix}"

    def status_message(self, server: McpServerConfig | None) -> str:
        """Keep startup notices short; offer recovery only in the status inspector."""

        if self.code == "login-required":
            return self.message
        if self.code == "missing-executable":
            hint = "Verify the launcher and set command to its absolute path."
            if self.candidate_directory:
                hint = f"Matching name in {self.candidate_directory}. {hint}"
        elif self.code == "not-executable":
            hint = "Check that command points to an executable file you can run."
        elif self.code == "missing-environment":
            hint = "Set the referenced variables in Wisp's launch environment, then restart Wisp."
        elif self.code == "invalid-header":
            hint = "Check headers and headers_from for empty values or invalid whitespace."
        elif self.code in {"timeout", "discovery-timeout"}:
            limit = server.startup_timeout_seconds if server else None
            hint = "Check server responsiveness."
            if limit is not None and limit < 300:
                hint += f" For slow servers, raise startup_timeout_seconds (currently {limit:g}s)."
        elif self.code == "resource-limit":
            hint = "Reduce the number or size of tool definitions the server advertises."
        elif self.code == "name-collision":
            hint = "Check the catalog for duplicate or conflicting tool names."
        elif self.code in {"invalid-discovery", "invalid-tool", "discovery-failed"}:
            hint = "Check the server's tools/list response and tool input schemas."
        elif server and server.url:
            hint = "Check network access and confirm the URL is a Streamable HTTP MCP endpoint."
        else:
            hint = "Check launch arguments and ensure stdout contains only MCP messages."
        return f"{self.message}. {hint}"


def _candidate_directory(command: str) -> str | None:
    """Look only for bare launcher names in known user bins. Never run a candidate."""

    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_+.-]{0,63}", command):
        return None
    try:
        home = Path.home()
        for directory in (".local/bin", "bin", ".cargo/bin", ".julia/bin"):
            candidate = home / directory / command
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return f"~/{directory}"
    except (OSError, RuntimeError):
        # A hint must never turn an isolated startup failure into a runtime error.
        return None
    return None


@dataclass(frozen=True, slots=True)
class _ConnectedServer:
    server: McpServerConfig
    client: Client
    definitions: tuple[McpToolDefinition, ...]
    definition_bytes: int
    release: anyio.Event


@dataclass(frozen=True, slots=True)
class _FailedServer:
    diagnostic: McpStartupDiagnostic


_ServerResult = TypeAliasType("_ServerResult", _ConnectedServer | _FailedServer)


class _DiscoveryRejected(Exception):
    def __init__(self, code: McpDiagnosticCode) -> None:
        self.code = code


class McpRuntime:
    """Own connected MCP clients until the containing Wisp runtime closes."""

    def __init__(
        self,
        servers: tuple[McpServerConfig, ...],
        api: ExtensionAPI,
        existing_tool_names: tuple[str, ...],
        token_store: McpTokenStore | None = None,
    ) -> None:
        self._servers = servers
        self._token_store = token_store or McpTokenStore()
        self._api = api
        self._existing_tool_names = existing_tool_names
        self._close_requested = anyio.Event()
        self._started = anyio.Event()
        self._owner_task: asyncio.Task[None] | None = None
        self._close_task: asyncio.Task[None] | None = None
        self._close_lock = asyncio.Lock()
        self._start_error: BaseException | None = None
        self._close_error: BaseException | None = None
        self._diagnostics: tuple[McpStartupDiagnostic, ...] = ()
        self._registered_tool_names: dict[str, tuple[str, ...]] = {
            server.name: () for server in servers
        }
        # The registered tools each server's `tool_safety` marks read-only.
        self._read_only_tool_names: dict[str, tuple[str, ...]] = {
            server.name: () for server in servers
        }
        # Registered tools whose server says they only read (`readOnlyHint`) and that
        # its `tool_safety` does not mention, mapped to their remote names. Shown to
        # the user to accept; never used as a tool's safety.
        self._read_only_hints: dict[str, dict[str, str]] = {server.name: {} for server in servers}
        self._disconnected_server_names: set[str] = set()
        # HTTP servers started with a saved OAuth sign-in.
        self._signed_in_server_names: set[str] = set()
        # Servers that refused Wisp, at startup or later: the user must sign in.
        self._sign_in_required_server_names: set[str] = set()

    @classmethod
    async def start(
        cls,
        servers: tuple[McpServerConfig, ...],
        *,
        api: ExtensionAPI,
        existing_tool_names: tuple[str, ...],
        token_store: McpTokenStore | None = None,
    ) -> McpRuntime:
        """Connect configured servers and register every accepted catalog.

        HTTP servers the user signed in to send their saved OAuth tokens from
        ``token_store`` (``~/.wisp/mcp-auth.json`` by default).
        """

        runtime = cls(servers, api, existing_tool_names, token_store)
        runtime._owner_task = asyncio.create_task(runtime._run_owner())
        try:
            await runtime._started.wait()
        except BaseException:
            runtime._owner_task.cancel()
            with anyio.CancelScope(shield=True), suppress(asyncio.CancelledError):
                await runtime._owner_task
            raise
        if runtime._start_error is not None:
            raise RuntimeError("Failed to initialize MCP runtime") from None
        return runtime

    @property
    def diagnostics(self) -> tuple[McpStartupDiagnostic, ...]:
        """Return sanitized startup diagnostics in server-name order."""

        return self._diagnostics

    @property
    def server_names(self) -> tuple[str, ...]:
        """Return configured server names without exposing launch configuration."""

        return tuple(server.name for server in self._servers)

    def tool_names_for(self, server_name: str) -> tuple[str, ...]:
        """Return tool names registered by this runtime for one configured server."""

        return self._registered_tool_names.get(server_name, ())

    def read_only_tool_names_for(self, server_name: str) -> tuple[str, ...]:
        """Return the registered tools of one server that are read-only, in order.

        A tool is read-only when its server's `tool_safety` marks it so, as it was
        when the server last started. Only these can a codemode script, a subagent
        or plan mode call.
        """

        return self._read_only_tool_names.get(server_name, ())

    def read_only_hints_for(self, server_name: str) -> dict[str, str]:
        """Return the tools one server says are read-only, which `tool_safety` leaves unset.

        The hint is the server's own claim, so it never makes a tool read-only: the
        user may copy it into `tool_safety`, which an explicit entry would override.

        Returns:
            dict[str, str]: Registered tool names mapped to their remote names, in
                the server's order, as the server last started.
        """

        return dict(self._read_only_hints.get(server_name, {}))

    def is_signed_in(self, server_name: str) -> bool:
        """Return whether ``server_name`` started with a saved OAuth sign-in."""

        return server_name in self._signed_in_server_names

    def needs_sign_in(self, server_name: str) -> bool:
        """Return whether ``server_name`` refused Wisp, at startup or since."""

        return server_name in self._sign_in_required_server_names

    def is_connected(self, server_name: str) -> bool:
        """Return whether one registered server's transport remains live."""

        return bool(self.tool_names_for(server_name)) and (
            server_name not in self._disconnected_server_names
        )

    async def aclose(self) -> None:
        """Close all MCP clients safely; repeated and concurrent calls share cleanup."""

        async with self._close_lock:
            if self._close_task is None:
                self._close_task = asyncio.create_task(self._close())
            close_task = self._close_task
        try:
            await asyncio.shield(close_task)
        except asyncio.CancelledError:
            await asyncio.shield(close_task)
            raise

    async def _close(self) -> None:
        self._close_requested.set()
        owner_task = self._owner_task
        if owner_task is not None:
            await owner_task
        if self._close_error is not None:
            raise RuntimeError("Failed to close MCP runtime") from None

    async def _run_owner(self) -> None:
        connected: list[_ConnectedServer] = []
        try:
            send, receive = anyio.create_memory_object_stream[_ServerResult](len(self._servers))
            async with send, receive, anyio.create_task_group() as task_group:
                for server in self._servers:
                    task_group.start_soon(self._run_server, server, send.clone())
                results = [await receive.receive() for _ in self._servers]
                connected = [result for result in results if isinstance(result, _ConnectedServer)]
                self._diagnostics = self._register_results(results)
                self._started.set()
                if any(not result.release.is_set() for result in connected):
                    await self._close_requested.wait()
                for result in connected:
                    result.release.set()
        except asyncio.CancelledError:
            raise
        except BaseException as exc:
            if self._started.is_set():
                self._close_error = exc
            else:
                self._start_error = exc
            self._started.set()
            for result in connected:
                result.release.set()

    async def _run_server(
        self,
        server: McpServerConfig,
        send: anyio.abc.ObjectSendStream[_ServerResult],
    ) -> None:
        async with send:
            failure = await self._run_attempt(server, send)
            # A lost OAuth refresh response can leave a single-use token consumed.
            # The SDK owns that exchange, so don't replay a signed-in startup.
            retry = server.name not in self._signed_in_server_names and failure in {
                "timeout",
                "discovery-timeout",
                "connection-error",
                "discovery-connection-error",
            }
            if retry:
                # The previous client and its transport have exited. Their disconnect
                # callback must not mark the new connection as already closed.
                await asyncio.sleep(_STARTUP_RETRY_DELAY_SECONDS)
                self._disconnected_server_names.discard(server.name)
                failure = await self._run_attempt(server, send)
            if failure is not None:
                directory = None
                if failure == "missing-executable" and server.command:
                    # A slow home mount must not hold up other servers or the first prompt.
                    with anyio.move_on_after(0.25):
                        directory = await anyio.to_thread.run_sync(
                            _candidate_directory, server.command, abandon_on_cancel=True
                        )
                diagnostic = McpStartupDiagnostic(
                    server.name, failure, retried=retry, candidate_directory=directory
                )
                await send.send(_FailedServer(diagnostic))

    async def _run_attempt(
        self,
        server: McpServerConfig,
        send: anyio.abc.ObjectSendStream[_ServerResult],
    ) -> McpDiagnosticCode | None:
        """Own a single client until shutdown, returning only pre-publication failures.

        Args:
            server (McpServerConfig): Server to connect and discover.
            send (ObjectSendStream): Receives the live client once discovery succeeds.

        Returns:
            McpDiagnosticCode | None: Startup failure, or None once the client was published.
        """
        try:
            environment = _server_environment(server)
            headers = _server_headers(server)
        except _DiscoveryRejected as exc:
            return exc.code

        release = anyio.Event()
        reported = False
        unauthorized = False
        stage: Literal["connect", "discover"] = "connect"

        def mark_unauthorized() -> None:
            # A server with its own Authorization header cannot sign in; its
            # refusal is reported as unavailable instead.
            if uses_header_authorization(server):
                return
            nonlocal unauthorized
            unauthorized = True
            self._sign_in_required_server_names.add(server.name)

        try:
            async with AsyncExitStack() as stack:
                if server.url is not None:
                    oauth = await stored_oauth(
                        server,
                        self._token_store,
                        on_sign_in_required=lambda: self._sign_in_required_server_names.add(
                            server.name
                        ),
                    )
                    if oauth is not None:
                        self._signed_in_server_names.add(server.name)
                    transport = bounded_http_client(
                        server.url,
                        on_disconnect=lambda: self._disconnected_server_names.add(server.name),
                        headers=headers,
                        auth=oauth,
                        on_unauthorized=mark_unauthorized,
                    )
                else:
                    assert server.command is not None
                    errlog = stack.enter_context(Path(os.devnull).open("w", encoding="utf-8"))
                    parameters = StdioServerParameters(
                        command=server.command,
                        args=list(server.args),
                        env=environment,
                        cwd=_safe_server_cwd(),
                    )
                    transport = bounded_stdio_client(
                        parameters,
                        errlog=errlog,
                        on_disconnect=lambda: self._disconnected_server_names.add(server.name),
                    )
                async with asyncio.timeout(server.startup_timeout_seconds):
                    client = await stack.enter_async_context(Client(transport, cache=None))
                    stage = "discover"
                    definitions, definition_bytes = await _discover_tools(client)
                await send.send(
                    _ConnectedServer(
                        server=server,
                        client=client,
                        definitions=definitions,
                        definition_bytes=definition_bytes,
                        release=release,
                    )
                )
                reported = True
                await release.wait()
        except Exception as exc:  # noqa: BLE001 - transport and server details are untrusted
            if reported:
                # A failed live connection is isolated. Explicit shutdown still reports
                # cleanup failures through the runtime's redacted close error.
                if unauthorized or _found(exc, McpLoginRequired) is not None:
                    # A sign-in that stopped working mid-session is reported as
                    # needing a new one, not as a failure to shut down.
                    self._sign_in_required_server_names.add(server.name)
                elif release.is_set():
                    self._close_error = exc
            elif unauthorized or _found(exc, McpLoginRequired) is not None:
                return "login-required"
            else:
                return _startup_failure(exc, server, stage)
        finally:
            self._disconnected_server_names.add(server.name)
        return None

    def _register_results(
        self,
        results: list[_ServerResult],
    ) -> tuple[McpStartupDiagnostic, ...]:
        diagnostics: list[McpStartupDiagnostic] = []
        registered_names = set(self._existing_tool_names)
        registered_tools = 0
        registered_definition_bytes = 0

        for result in sorted(
            results,
            key=lambda item: (
                item.server.name
                if isinstance(item, _ConnectedServer)
                else item.diagnostic.server_name
            ),
        ):
            if isinstance(result, _FailedServer):
                diagnostics.append(result.diagnostic)
                continue
            if not result.definitions:
                result.release.set()
                continue
            if (
                registered_tools + len(result.definitions) > MAX_MCP_TOOLS
                or registered_definition_bytes + result.definition_bytes
                > MAX_MCP_TOOL_DEFINITION_BYTES
            ):
                diagnostics.append(McpStartupDiagnostic(result.server.name, "resource-limit"))
                result.release.set()
                continue
            try:
                tools = tuple(
                    adapt_mcp_tool(server=result.server, tool=definition, client=result.client)
                    for definition in result.definitions
                )
            except Exception:  # noqa: BLE001 - remote definitions are untrusted
                diagnostics.append(McpStartupDiagnostic(result.server.name, "invalid-tool"))
                result.release.set()
                continue
            names = [tool.name for tool in tools]
            if len(names) != len(set(names)) or any(name in registered_names for name in names):
                diagnostics.append(McpStartupDiagnostic(result.server.name, "name-collision"))
                result.release.set()
                continue
            for tool in tools:
                # Both transports safely multiplex concurrent read-only calls by
                # JSON-RPC request id (single stdio writer; per-POST HTTP tasks,
                # serialized across response headers while OAuth holds its lock).
                # Only explicit `tool_safety = "read"` qualifies, never `readOnlyHint`.
                execution = (
                    ToolExecutionMetadata(parallel_safe=True) if tool.safety == "read" else None
                )
                self._api.register_tool(cast(Tool, tool), execution=execution, replace=False)
            self._registered_tool_names[result.server.name] = tuple(names)
            self._read_only_tool_names[result.server.name] = tuple(
                tool.name for tool in tools if tool.safety == "read"
            )
            configured = dict(result.server.tool_safety)
            # A name `tool_safety` cannot hold is never offered: marking it would
            # fail, and with it every tool offered beside it.
            self._read_only_hints[result.server.name] = {
                tool.name: tool.remote_name
                for tool, definition in zip(tools, result.definitions, strict=True)
                if _hints_read_only(definition)
                and tool.remote_name not in configured
                and is_tool_safety_name(tool.remote_name)
            }
            registered_names.update(names)
            registered_tools += len(tools)
            registered_definition_bytes += result.definition_bytes
        return tuple(diagnostics)


def _hints_read_only(definition: McpToolDefinition) -> bool:
    # Only an explicit `true` counts; a missing or null hint means "may write".
    annotations = definition.annotations
    return annotations is not None and annotations.read_only_hint is True


async def _discover_tools(client: Client) -> tuple[tuple[McpToolDefinition, ...], int]:
    definitions: list[McpToolDefinition] = []
    names: set[str] = set()
    seen_cursors: set[str] = set()
    cursor: str | None = None
    definition_bytes = 0

    for _ in range(MAX_MCP_DISCOVERY_PAGES):
        page = await client.list_tools(cursor=cursor)
        # A server has no tool count of its own: its definition bytes are bounded
        # below, and no server can contribute more tools than all servers may.
        if len(definitions) + len(page.tools) > MAX_MCP_TOOLS:
            raise _DiscoveryRejected("resource-limit")
        for definition in page.tools:
            if definition.name in names:
                raise _DiscoveryRejected("invalid-discovery")
            names.add(definition.name)
            try:
                serialized = definition.model_dump_json(by_alias=True, exclude_none=True)
                definition_bytes += len(serialized.encode("utf-8"))
            except (RecursionError, TypeError, UnicodeError, ValueError):
                raise _DiscoveryRejected("invalid-discovery") from None
            if definition_bytes > MAX_MCP_TOOL_DEFINITION_BYTES_PER_SERVER:
                raise _DiscoveryRejected("resource-limit")
            definitions.append(definition)
        next_cursor = page.next_cursor
        if next_cursor is None:
            return tuple(definitions), definition_bytes
        if next_cursor in seen_cursors:
            raise _DiscoveryRejected("invalid-discovery")
        seen_cursors.add(next_cursor)
        cursor = next_cursor
    raise _DiscoveryRejected("resource-limit")


def _startup_failure(
    exc: Exception, server: McpServerConfig, stage: Literal["connect", "discover"]
) -> McpDiagnosticCode:
    # The SDK can wrap transport errors in task groups. Never expose their text.
    if rejected := _found(exc, _DiscoveryRejected):
        return rejected.code
    if server.command and stage == "connect":
        if _found(exc, FileNotFoundError):
            return "missing-executable"
        if _found(exc, PermissionError):
            return "not-executable"
    if _found(exc, TimeoutError) or _found(exc, httpx2.TimeoutException):
        return "timeout" if stage == "connect" else "discovery-timeout"
    if not _found(exc, ssl.SSLError) and (
        _found(exc, ConnectionError) or _found(exc, httpx2.NetworkError)
    ):
        return "connection-error" if stage == "connect" else "discovery-connection-error"
    return "unavailable" if stage == "connect" else "discovery-failed"


def _server_environment(server: McpServerConfig) -> dict[str, str]:
    environment = {name: value.get_secret_value() for name, value in server.env}
    for name in server.env_from:
        value = os.environ.get(name)
        if value is None:
            raise _DiscoveryRejected("missing-environment")
        environment[name] = value
    return environment


def _server_headers(server: McpServerConfig) -> dict[str, str]:
    try:
        return resolve_headers(server)
    except HeaderUnavailable as exc:
        raise _DiscoveryRejected(exc.code) from None


def _found(exc: BaseException, kind: type[E], depth: int = 0) -> E | None:
    """Return the first ``kind`` raised anywhere in ``exc``, including task groups."""

    if depth > 16:
        return None
    if isinstance(exc, kind):
        return exc
    if isinstance(exc, BaseExceptionGroup):
        for inner in exc.exceptions:
            if (found := _found(inner, kind, depth + 1)) is not None:
                return found
    cause = exc.__cause__ or exc.__context__
    return _found(cause, kind, depth + 1) if cause is not None else None


def _safe_server_cwd() -> Path:
    return Path.home().expanduser().resolve(strict=False)


__all__ = ["McpRuntime", "McpStartupDiagnostic"]
