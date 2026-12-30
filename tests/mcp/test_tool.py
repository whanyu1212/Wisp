"""Tests for adapting connected MCP tools to Wisp tools."""

from __future__ import annotations

import base64
import json
from pathlib import Path
from typing import Any

import anyio
import pytest
from mcp.client import Client
from mcp.server.mcpserver import MCPServer
from mcp.types import (
    AudioContent,
    CallToolResult,
    ImageContent,
    TextContent,
    ToolAnnotations,
)
from mcp.types import (
    Tool as McpToolDefinition,
)

from tests.support.paths import TESTS_DIR
from wisp.images import MAX_IMAGE_BYTES
from wisp.mcp.config import McpServerConfig
from wisp.mcp.tool import (
    McpTool,
    McpToolDefinitionError,
    adapt_mcp_tool,
    mcp_tool_name,
)
from wisp.runtime.registry import ToolRegistry
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.context import ToolContext
from wisp.tools.policy import ToolPolicy
from wisp.tools.result import ToolError


class ScriptedMcpClient:
    def __init__(
        self,
        result: CallToolResult | None = None,
        *,
        error: Exception | None = None,
        checkpoint: bool = False,
    ) -> None:
        self.result = result or CallToolResult(content=[])
        self.error = error
        self.checkpoint = checkpoint
        self.calls: list[tuple[str, dict[str, Any] | None]] = []

    async def call_tool(
        self,
        name: str,
        arguments: dict[str, Any] | None = None,
    ) -> CallToolResult:
        self.calls.append((name, arguments))
        if self.checkpoint:
            await anyio.sleep(0)
        if self.error is not None:
            raise self.error
        return self.result


def _definition(
    name: str = "search",
    *,
    description: str | None = "Search remote records",
    input_schema: dict[str, object] | None = None,
    output_schema: dict[str, object] | None = None,
    annotations: ToolAnnotations | None = None,
) -> McpToolDefinition:
    return McpToolDefinition(
        name=name,
        description=description,
        inputSchema=(
            input_schema if input_schema is not None else {"type": "object", "properties": {}}
        ),
        outputSchema=output_schema,
        annotations=annotations,
    )


def _server(**values: object) -> McpServerConfig:
    return McpServerConfig(name="docs", command="server", **values)


def test_adapt_mcp_tool_exposes_provider_spec_and_default_safety() -> None:
    client = ScriptedMcpClient()
    adapted = adapt_mcp_tool(server=_server(), tool=_definition(), client=client)
    registry = ToolRegistry()
    registry.register(adapted)

    assert adapted.name == "mcp__docs__search"
    assert adapted.remote_name == "search"
    assert adapted.server_name == "docs"
    assert adapted.description == "MCP server docs: Search remote records"
    assert adapted.safety == "command"
    assert registry.specs()[0].name == adapted.name
    assert registry.specs()[0].input_schema == adapted.input_schema


@pytest.mark.parametrize(
    ("output_schema", "kept"),
    [
        (None, None),
        ({"type": "object", "properties": {"id": {"type": "integer"}}}, True),
        # Not an object, or not a valid schema: the tool still works, returning text.
        ({"type": "array"}, None),
        ({"type": "object", "properties": {"id": {"type": 7}}}, None),
    ],
    ids=["none", "object", "not-object", "invalid"],
)
def test_output_schema_kept_only_when_valid(
    output_schema: dict[str, object] | None, kept: bool | None
) -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(output_schema=output_schema),
        client=ScriptedMcpClient(),
    )

    assert adapted.output_schema == (output_schema if kept else None)


def test_structured_content_kept_beside_text(tmp_path: Path) -> None:
    """The text is what the model reads; the structured content rides along for scripts."""

    client = ScriptedMcpClient(
        CallToolResult(
            content=[TextContent(type="text", text='{"id": 7}')],
            structuredContent={"id": 7},
        )
    )
    adapted = adapt_mcp_tool(server=_server(), tool=_definition(), client=client)

    result = anyio.run(lambda: adapted.run({}, ToolContext(cwd=tmp_path)))

    assert (result.text, result.structured) == ('{"id": 7}', {"id": 7})


@pytest.mark.parametrize("safety", ["read", "mutating", "command"])
def test_user_safety_override_uses_exact_remote_name(safety: str) -> None:
    server = _server(tool_safety={"search": safety, "other": "read"})

    adapted = adapt_mcp_tool(
        server=server,
        tool=_definition(annotations=ToolAnnotations(readOnlyHint=True)),
        client=ScriptedMcpClient(),
    )

    assert adapted.safety == safety


def test_server_read_only_annotation_cannot_weaken_default_safety() -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(annotations=ToolAnnotations(readOnlyHint=True)),
        client=ScriptedMcpClient(),
    )

    assert adapted.safety == "command"


def test_existing_policy_and_approval_use_adapted_safety() -> None:
    default_tool = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(),
    )
    read_tool = adapt_mcp_tool(
        server=_server(tool_safety={"search": "read"}),
        tool=_definition(),
        client=ScriptedMcpClient(),
    )
    approval = ToolApprovalPolicy.require_approval()
    read_policy = ToolPolicy.allow_read_tools()

    assert approval.requires_approval(default_tool) is True
    assert approval.requires_approval(read_tool) is False
    assert read_policy.allows(default_tool) is False
    assert read_policy.allows(read_tool) is True


def test_description_fallback_and_bound() -> None:
    fallback = adapt_mcp_tool(
        server=_server(),
        tool=_definition(description=None),
        client=ScriptedMcpClient(),
    )
    bounded = adapt_mcp_tool(
        server=_server(),
        tool=_definition(description="x" * 5_000),
        client=ScriptedMcpClient(),
    )

    assert fallback.description == "MCP server docs: MCP tool search"
    assert len(bounded.description.encode("utf-8")) <= 4_096
    assert bounded.description.endswith("[truncated]")


def test_non_utf8_name_and_description_are_rejected() -> None:
    for definition in (
        _definition(name="\ud800"),
        _definition(description="\ud800"),
    ):
        with pytest.raises(McpToolDefinitionError):
            adapt_mcp_tool(
                server=_server(),
                tool=definition,
                client=ScriptedMcpClient(),
            )


def test_tool_name_is_readable_when_already_provider_safe() -> None:
    assert mcp_tool_name("github", "get_issue") == "mcp__github__get_issue"


def test_tool_name_hashes_invalid_and_oversized_names_deterministically() -> None:
    dotted = mcp_tool_name("github", "tools.search/v2")
    same = mcp_tool_name("github", "tools.search/v2")
    normalized_collision = mcp_tool_name("github", "tools:search/v2")
    oversized = mcp_tool_name("a" * 32, "x" * 128)

    assert dotted == same
    assert dotted != normalized_collision
    assert _provider_safe(dotted)
    assert _provider_safe(oversized)


def test_normalized_tool_name_cannot_overlap_direct_name_namespace() -> None:
    normalized = mcp_tool_name("docs", "foo.")
    direct_lookalike = normalized.removeprefix("mcp__docs__")

    assert mcp_tool_name("docs", direct_lookalike) != normalized


def test_tool_names_are_namespaced_by_server() -> None:
    assert mcp_tool_name("github", "search") != mcp_tool_name("gitlab", "search")


def test_schema_is_deeply_copied_and_defaults_to_object() -> None:
    properties: dict[str, object] = {"query": {"type": "string"}}
    schema = {"properties": properties}
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(input_schema=schema),
        client=ScriptedMcpClient(),
    )

    properties["query"] = {"type": "integer"}

    assert adapted.input_schema == {
        "properties": {"query": {"type": "string"}},
        "type": "object",
    }


@pytest.mark.parametrize(
    "schema",
    [
        {"type": "array"},
        {"type": "object", "default": float("nan")},
        {"type": "object", "secret-schema-value": {1, 2}},
        {"type": "object", "description": "\ud800"},
        {"type": "object", "required": "query"},
        {"type": "object", "$schema": {}},
        {"type": "object", "$schema": "https://invalid.example/schema"},
        {"description": "x" * 65_518},
        {"type": "object", "description": "x" * 65_536},
    ],
)
def test_invalid_schemas_are_rejected_without_echoing_content(
    schema: dict[str, object],
) -> None:
    with pytest.raises(McpToolDefinitionError) as captured:
        adapt_mcp_tool(
            server=_server(),
            tool=_definition(input_schema=schema),
            client=ScriptedMcpClient(),
        )

    assert "secret-schema-value" not in str(captured.value)
    assert str(captured.value) == "Invalid MCP tool definition for docs/search"


def test_recursive_schema_is_rejected() -> None:
    schema: dict[str, object] = {"type": "object"}
    schema["self"] = schema

    with pytest.raises(McpToolDefinitionError):
        adapt_mcp_tool(
            server=_server(),
            tool=_definition(input_schema=schema),
            client=ScriptedMcpClient(),
        )


def test_invocation_uses_exact_remote_name_and_preserves_text_order() -> None:
    client = ScriptedMcpClient(
        CallToolResult(
            content=[TextContent(text="first"), TextContent(text="second")],
        )
    )
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(name="remote.search"),
        client=client,
    )

    result = anyio.run(
        adapted.run,
        {"query": "wisp"},
        ToolContext(cwd=_test_cwd()),
    )

    assert client.calls == [("remote.search", {"query": "wisp"})]
    assert result.text == "first\nsecond"
    assert result.truncated is False


def test_successful_output_is_bounded() -> None:
    client = ScriptedMcpClient(CallToolResult(content=[TextContent(text="abcdef")]))
    adapted = adapt_mcp_tool(server=_server(), tool=_definition(), client=client)

    result = anyio.run(
        adapted.run,
        {},
        ToolContext(cwd=_test_cwd(), max_output_bytes=5, max_output_lines=10),
    )

    assert result.text == "[trun"
    assert result.truncated is True


def test_remote_error_becomes_bounded_tool_error() -> None:
    client = ScriptedMcpClient(
        CallToolResult(content=[TextContent(text="sensitive-detail" * 10)], isError=True)
    )
    adapted = adapt_mcp_tool(server=_server(), tool=_definition(), client=client)

    with pytest.raises(ToolError) as captured:
        anyio.run(
            adapted.run,
            {},
            ToolContext(cwd=_test_cwd(), max_output_bytes=20, max_output_lines=10),
        )

    assert len(str(captured.value).encode("utf-8")) <= 20
    assert "sensitive-detail" not in str(captured.value)


def test_empty_remote_error_uses_generic_message() -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(CallToolResult(content=[], isError=True)),
    )

    with pytest.raises(ToolError, match="MCP tool reported an error"):
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))


@pytest.mark.parametrize(
    ("result", "secret"),
    [
        pytest.param(
            CallToolResult(content=[], structuredContent={"secret": "structured-result"}),
            "structured-result",
            id="structured-only",
        ),
        pytest.param(
            CallToolResult(
                content=[TextContent(text="")],
                structuredContent={"secret": "structured-result"},
            ),
            "structured-result",
            id="structured-with-empty-text",
        ),
        pytest.param(
            CallToolResult(
                content=[
                    TextContent(text="safe"),
                    AudioContent(data="c2VjcmV0", mimeType="audio/wav"),
                ]
            ),
            "c2VjcmV0",
            id="audio",
        ),
    ],
)
def test_non_text_result_is_rejected_without_exposing_payload(
    result: CallToolResult, secret: str
) -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(result),
    )

    with pytest.raises(ToolError, match="unsupported non-text content") as captured:
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))

    assert secret not in str(captured.value)


def _sample_png_bytes() -> bytes:
    return (TESTS_DIR / "fixtures" / "images" / "pixel.png").read_bytes()


def test_image_content_with_and_without_text_returns_validated_bytes() -> None:
    png = _sample_png_bytes()
    b64 = base64.b64encode(png).decode("ascii")
    client_with_text = ScriptedMcpClient(
        CallToolResult(
            content=[
                TextContent(text="Screenshot captured"),
                ImageContent(data=b64, mimeType="image/png"),
            ]
        )
    )
    adapted = adapt_mcp_tool(
        server=_server(), tool=_definition(name="screenshot"), client=client_with_text
    )
    result = anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))

    assert result.text == "Screenshot captured"
    assert result.images == (png,)

    # Image-only result with wrapped newlines and structuredContent should also succeed.
    wrapped = f"{b64[:20]}\n{b64[20:]}"
    adapted_only = adapt_mcp_tool(
        server=_server(),
        tool=_definition(name="screenshot"),
        client=ScriptedMcpClient(
            CallToolResult(
                content=[ImageContent(data=wrapped, mimeType="image/png")],
                structuredContent={"url": "https://example.test"},
            )
        ),
    )
    image_only = anyio.run(adapted_only.run, {}, ToolContext(cwd=_test_cwd()))

    assert "image/png" in image_only.text
    assert "3x2 px" in image_only.text
    assert image_only.images == (png,)
    assert image_only.structured == {"url": "https://example.test"}


@pytest.mark.parametrize(
    ("data", "secret"),
    [
        ("secret-data", "secret-data"),
        (base64.b64encode(b"<svg xmlns='http://www.w3.org/2000/svg'/>").decode("ascii"), "<svg"),
        ("A" * (((MAX_IMAGE_BYTES + 2) // 3) * 4 + 4), "AAAA"),
        ("A" * (MAX_IMAGE_BYTES * 2 + 4), "AAAA"),
    ],
    ids=["invalid-base64", "unsupported-format", "oversized-compact", "oversized-raw"],
)
def test_invalid_or_oversized_image_content_is_rejected_safely(data: str, secret: str) -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(
            CallToolResult(content=[ImageContent(data=data, mimeType="image/png")])
        ),
    )

    with pytest.raises(ToolError, match="invalid image content") as captured:
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))

    assert captured.value.failure_code == "invalid_result"
    assert secret not in str(captured.value)


def test_more_than_six_images_from_mcp_is_rejected() -> None:
    b64 = base64.b64encode(_sample_png_bytes()).decode("ascii")
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(
            CallToolResult(content=[ImageContent(data=b64, mimeType="image/png") for _ in range(7)])
        ),
    )

    with pytest.raises(ToolError, match="more than 6 images") as captured:
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))

    assert captured.value.failure_code == "invalid_result"


def test_is_error_strips_image_content_and_raises_text_error() -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(
            CallToolResult(
                content=[
                    TextContent(text="navigation timed out"),
                    ImageContent(data="not-even-valid-base64", mimeType="image/png"),
                ],
                isError=True,
            )
        ),
    )

    with pytest.raises(ToolError, match="navigation timed out"):
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))


def test_non_utf8_text_result_is_rejected() -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(CallToolResult(content=[TextContent(text="\ud800")])),
    )

    with pytest.raises(ToolError, match="invalid text content") as captured:
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))

    assert "\ud800" not in str(captured.value)


def test_client_exception_does_not_expose_transport_details() -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(error=RuntimeError("token=super-secret")),
    )

    with pytest.raises(ToolError) as captured:
        anyio.run(adapted.run, {}, ToolContext(cwd=_test_cwd()))

    assert str(captured.value) == "MCP tool call failed"
    assert captured.value.__cause__ is None


def test_cancellation_propagates() -> None:
    adapted = adapt_mcp_tool(
        server=_server(),
        tool=_definition(),
        client=ScriptedMcpClient(checkpoint=True),
    )

    async def run() -> bool:
        completed = False
        with anyio.CancelScope() as scope:
            scope.cancel()
            await adapted.run({}, ToolContext(cwd=_test_cwd()))
            completed = True
        return completed

    assert anyio.run(run) is False


def test_official_sdk_in_memory_tool_round_trip() -> None:
    server = MCPServer("wisp-test")

    @server.tool()
    def add(left: int, right: int) -> str:
        return f"sum={left + right}"

    async def run() -> tuple[str, str, object]:
        async with Client(server, cache=None) as client:
            definitions = await client.list_tools()
            adapted = adapt_mcp_tool(
                server=_server(),
                tool=definitions.tools[0],
                client=client,
            )
            result = await adapted.run(
                {"left": 2, "right": 3},
                ToolContext(cwd=_test_cwd()),
            )
            return adapted.remote_name, result.text, adapted.input_schema

    remote_name, text, schema = anyio.run(run)

    assert remote_name == "add"
    assert text == "sum=5"
    assert isinstance(schema, dict)
    assert schema["type"] == "object"


def _provider_safe(name: str) -> bool:
    return len(name) <= 64 and all(character.isalnum() or character in "_-" for character in name)


def _test_cwd() -> Path:
    return TESTS_DIR


@pytest.mark.parametrize(
    ("message", "arguments", "expected"),
    [
        (
            "$.status: Unsupported operator $nin for StatusBlockFilter. "
            "Expected StatusBlockFilter:\ntype EqualValueOperators<T> = { $is?: T; $not?: T };",
            {"filter": {"status": {"$nin": ["private-value"]}}},
            "$is and $not",
        ),
        (
            "Invalid selection:\n- 'Issue' has no field 'parent'. "
            "Available fields: id, title, parentIssue",
            {"select": {"parent": True}},
            "parentIssue",
        ),
        (
            "Unsupported filter field $.id. Filterable fields: createdAt, status",
            {"filter": {"id": "private-value"}},
            "by ID",
        ),
        (
            "Unsupported filter field $.owner. Filterable fields: status",
            {"filter": {"owner": "private-value"}},
            "filter.owner",
        ),
    ],
)
def test_mcp_validation_guidance_survives_only_in_this_context(
    tmp_path: Path, message: str, arguments: dict[str, object], expected: str
) -> None:
    from wisp.mcp.discovery import McpCatalog, McpDescribeTool
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolDescribeTool

    client = ScriptedMcpClient(
        CallToolResult(isError=True, content=[TextContent(type="text", text=message)])
    )

    def adapt() -> McpTool:
        return adapt_mcp_tool(server=_server(), tool=_definition("ListIssues"), client=client)

    tool = adapt()
    context = ToolContext(cwd=tmp_path)
    with pytest.raises(ToolError) as exc:
        anyio.run(lambda: tool.run(arguments, context))
    assert exc.value.failure_code == "invalid_arguments"
    assert not exc.value.retryable
    assert str(exc.value) == message
    assert expected in (exc.value.recovery_hint or "")
    assert "private-value" not in (exc.value.recovery_hint or "")

    def describe(target: McpTool, current: ToolContext) -> str:
        reader = McpDescribeTool(McpCatalog.from_tools([target]))
        return anyio.run(lambda: reader.run({"name": target.name}, current)).text

    assert expected in describe(tool, context)
    assert expected not in describe(tool, ToolContext(cwd=tmp_path))
    assert expected not in describe(adapt(), context)
    reader = ToolDescribeTool(ToolCatalog((DiscoveryEntry(tool, "mcp:docs"),)))
    assert expected in anyio.run(lambda: reader.run({"name": tool.name}, context)).text
    assert len(client.calls) == 1


@pytest.mark.parametrize(
    "message",
    [
        "Access denied",
        "Error executing tool other: $.status: Unsupported operator $is for StatusBlockFilter.",
        "$.status: Unsupported operator $nin for StatusBlockFilter.",
        "Unsupported filter field $.id. Filterable fields: name",
        "Invalid selection:\n- 'Issue' has no field 'parent'. Available fields: id",
    ],
)
def test_unmatched_mcp_errors_remain_unclassified(tmp_path: Path, message: str) -> None:
    client = ScriptedMcpClient(
        CallToolResult(isError=True, content=[TextContent(type="text", text=message)])
    )
    tool = adapt_mcp_tool(server=_server(), tool=_definition(), client=client)
    with pytest.raises(ToolError) as exc:
        anyio.run(
            lambda: tool.run(
                {"filter": {"status": {"$is": "secret"}}, "select": {"title": True}},
                ToolContext(cwd=tmp_path),
            )
        )
    assert exc.value.failure_code is None
    assert exc.value.recovery_hint is None


def test_repeated_mcp_hint_refreshes_recency(tmp_path: Path) -> None:
    client = ScriptedMcpClient()
    tool = adapt_mcp_tool(server=_server(), tool=_definition(), client=client)
    context = ToolContext(cwd=tmp_path)
    for field in ("a", "b", "c", "a", "d"):
        message = f"Unsupported filter field $.{field}. Filterable fields: status"
        client.result = CallToolResult(
            isError=True, content=[TextContent(type="text", text=message)]
        )
        with pytest.raises(ToolError):
            anyio.run(tool.run, {"filter": {field: True}}, context)
    notes = context.mcp_schema_memory.for_tool(tool)
    assert [note.split()[0] for note in notes] == ["filter.d", "filter.a", "filter.c"]


@pytest.mark.parametrize("route", ["direct", "proxy", "script"])
def test_malformed_mcp_child_stops_before_approval(tmp_path: Path, route: str) -> None:
    from wisp.coding.tool_execution import ConfiguredToolExecutor
    from wisp.events import ToolExecutionEnded
    from wisp.mcp.discovery import McpCatalog
    from wisp.providers.events import ToolCall

    client = ScriptedMcpClient()
    schema = {
        "properties": {"rows": {"type": "array", "items": {"type": "object", "required": ["id"]}}}
    }
    tool = adapt_mcp_tool(server=_server(), tool=_definition(input_schema=schema), client=client)
    registry = ToolRegistry()
    registry.register(tool)
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy(),
        mcp_catalog=McpCatalog.from_tools([tool]),
    )
    args: dict[str, object] = {"rows": [{"id": "private-value"}, {}]}
    name = tool.name
    if route == "proxy":
        args = {"name": name, "arguments": args}
        name = "mcp_call"
    call = ToolCall(call_id="invalid", name=name, arguments=args)

    async def run() -> str:
        if route == "script":
            child = await executor.run_codemode(call)
            assert child.is_error
            return child.text
        events = [e async for e in executor.execute(call)]
        ended = next(e for e in events if isinstance(e, ToolExecutionEnded))
        assert ended.failure_code == "invalid_arguments"
        return ended.output

    message = anyio.run(run)
    assert "rows[1].id" in message and "private-value" not in message
    assert not client.calls


@pytest.mark.parametrize(
    ("rule", "value", "invalid"),
    [
        ({"type": "object"}, [], True),
        ({"additionalProperties": {"required": ["id"]}}, {"private": {}}, True),
        (
            {"properties": {"fixed": {}}, "additionalProperties": {"required": ["id"]}},
            {"fixed": {}},
            False,
        ),
        ({"type": "array"}, {}, True),
        ({"additionalProperties": False}, {"private-value": True}, True),
        ({"type": "integer"}, "42", False),
        ({"type": ["array", "null"]}, None, False),
        (
            {"type": "object", "patternProperties": {"^p": {}}, "additionalProperties": False},
            {"private-value": True},
            False,
        ),
        ({"$ref": "https://example.invalid/schema", "required": ["id"]}, {}, False),
        ({"prefixItems": [{}], "items": {"required": ["id"]}}, [{}], False),
        ({"items": {"required": ["id"]}}, [{"id": 1}] * 500 + [{}], False),
    ],
)
def test_preflight_leaves_ambiguous_or_expensive_checks_to_server(
    rule: dict[str, object], value: object, invalid: bool
) -> None:
    tool = adapt_mcp_tool(
        server=_server(),
        tool=_definition(input_schema={"properties": {"input": rule}}),
        client=ScriptedMcpClient(),
    )
    error = tool.check_arguments({"input": value})
    assert bool(error) == invalid
    if error:
        assert "input" in error and "private" not in error


def test_issue_reader_guidance_is_scoped_and_advisory(tmp_path: Path) -> None:
    from wisp.mcp.discovery import McpCatalog, McpDescribeTool
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolDescribeTool

    definition = """type Issue = {
  properties: {
    parentIssue: Entity<Issue, "ref">;
    status: string; // Filter: StatusBlockFilter
    statusType: string; // Filter: StatusTypeBlockFilter
    private_data: string;
  };
};
type EqualValueOperators<T> = { $is?: T; $not?: T };
type StatusBlockFilter = EqualValueOperators<OneOrMany<StatusName>>;
type StatusTypeBlockFilter = EqualValueOperators<OneOrMany<StatusType>>;"""
    result = CallToolResult(
        content=[TextContent(type="text", text="private-data")],
        structuredContent={"entityTypes": [{"name": "Issue", "definition": definition}]},
    )
    client = ScriptedMcpClient(result)
    reader = adapt_mcp_tool(
        server=_server(), tool=_definition("DescribeEntityTypes"), client=client
    )

    def listing(connection: ScriptedMcpClient) -> McpTool:
        return adapt_mcp_tool(
            server=_server(),
            tool=_definition("ListIssues", description="Use DescribeEntityTypes"),
            client=connection,
        )

    target = listing(client)
    context = ToolContext(cwd=tmp_path)

    def describe(tool: McpTool, *others: McpTool) -> str:
        lookup = McpDescribeTool(McpCatalog.from_tools([tool, *others]))
        return anyio.run(lookup.run, {"name": tool.name}, context).text

    anyio.run(reader.run, {"types": ["Project"]}, context)
    assert "parentIssue" not in describe(target, reader)
    anyio.run(reader.run, {"types": ["Issue"]}, context)
    lookup = ToolDescribeTool(
        ToolCatalog(tuple(DiscoveryEntry(t, "mcp:docs") for t in (reader, target)))
    )
    details = json.loads(anyio.run(lookup.run, {"name": target.name}, context).text)
    for text in (
        describe(target, reader),
        " ".join(details["guidelines"]),
    ):
        assert '{"select":{"id":true,"parentIssue":{"select":{"id":true}}}}' in text
        assert "select.parentIssue" in text and "filter.status " in text and "$not" in text
        assert "filter.statusType " in text and "$not to exclude" in text
        assert "private" not in text
    assert "parentIssue" not in describe(target)
    assert "parentIssue" not in describe(listing(ScriptedMcpClient()), reader)
    assert target.check_arguments({"select": {"parent": True}}) is None
    client.result = CallToolResult(content=[TextContent(type="text", text="new schema")])
    anyio.run(reader.run, {"types": ["Issue"]}, context)
    assert "parentIssue" not in describe(target, reader)


def test_proxy_defers_reference_siblings_to_server(tmp_path: Path) -> None:
    from wisp.coding.tool_execution import ConfiguredToolExecutor
    from wisp.mcp.discovery import McpCatalog
    from wisp.providers.events import ToolCall

    client = ScriptedMcpClient()
    tool = adapt_mcp_tool(
        server=_server(),
        tool=_definition(
            input_schema={
                "$schema": "http://json-schema.org/draft-07/schema#",
                "$ref": "#/definitions/actual",
                "definitions": {"actual": {"type": "object"}},
                "required": ["ignored"],
            }
        ),
        client=client,
    )
    registry = ToolRegistry()
    registry.register(tool)
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_catalog=McpCatalog.from_tools([tool]),
    )
    result = anyio.run(
        executor.run_codemode,
        ToolCall(call_id="proxy", name="mcp_call", arguments={"name": tool.name, "arguments": {}}),
    )
    assert not result.is_error
    assert client.calls == [("search", {})]


@pytest.mark.parametrize(
    ("remote", "description", "selection", "expected"),
    [
        ("ListIssues", "Inspect DescribeEntityTypes.", {"type": "object"}, True),
        ("ListIssues", "Search issues.", {"description": "Use DescribeEntityTypes."}, True),
        ("ListIssues", "Search issues.", {"type": "object"}, False),
        ("ListIssues", "Inspect DescribeEntityTypes.", {"type": "array"}, False),
        (
            "ListIssues",
            "Inspect DescribeEntityTypes.",
            {"type": "object", "additionalProperties": False},
            False,
        ),
        ("ListNotes", "Inspect DescribeEntityTypes.", {"type": "object"}, False),
    ],
)
def test_direct_issue_selection_example(
    remote: str, description: str, selection: dict[str, object], expected: bool
) -> None:
    schema = {"type": "object", "properties": {"filter": {"type": "object"}, "select": selection}}
    tool = adapt_mcp_tool(
        server=_server(),
        tool=_definition(remote, description=description, input_schema=schema),
        client=ScriptedMcpClient(),
    )
    registry = ToolRegistry()
    registry.register(tool)
    (spec,) = registry.specs()
    example = '{"select":{"id":true,"parentIssue":{"select":{"id":true}}}}'
    assert (example in spec.description) == expected
    if not expected and selection == {"type": "object"}:
        assert "$not" not in spec.description
    assert spec.input_schema == schema


@pytest.mark.parametrize("padding", ["界" * 2048, "field\n" * 50])
def test_long_issue_description_keeps_whole_example(padding: str) -> None:
    definition = _definition(
        "ListIssues",
        description="Use DescribeEntityTypes.\n" + padding,
        input_schema={"properties": {"filter": {}, "select": {"type": "object"}}},
    )
    description = adapt_mcp_tool(
        server=_server(), tool=definition, client=ScriptedMcpClient()
    ).description
    assert len(description.encode()) <= 4096 and len(description.splitlines()) <= 40
    assert '{"filter":{"statusType":{"$not":"completed"}}}' in description
    assert "[truncated]" in description
    assert description.endswith('{"select":{"id":true,"parentIssue":{"select":{"id":true}}}}.')


def test_issue_filter_example_precedes_schema_read_with_referenced_select(tmp_path: Path) -> None:
    from wisp.mcp.discovery import McpCatalog, McpDescribeTool
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolDescribeTool

    schema = {
        "type": "object",
        "properties": {
            "select": {"description": "See DescribeEntityTypes.", "$ref": "#/$defs/Selection"},
            "filter": {
                "type": "object",
                "propertyNames": {"type": "string"},
                "additionalProperties": {},
            },
        },
        "$defs": {"Selection": {"type": "object"}},
    }
    client = ScriptedMcpClient()
    listing = adapt_mcp_tool(
        server=_server(), tool=_definition("ListIssues", input_schema=schema), client=client
    )
    context = ToolContext(cwd=tmp_path)
    name = {"name": listing.name}
    direct = ToolRegistry()
    direct.register(listing)
    mcp = McpDescribeTool(McpCatalog.from_tools([listing]))
    unified = ToolDescribeTool(ToolCatalog((DiscoveryEntry(listing, "mcp:docs"),)))
    for text in (
        direct.specs()[0].description,
        anyio.run(mcp.run, name, context).text,
        json.loads(anyio.run(unified.run, name, context).text)["description"],
    ):
        assert "If Issue" in text and "$is to match" in text and "$not to exclude" in text
        assert '{"filter":{"statusType":{"$not":"completed"}}}' in text
        assert "parentIssue" not in text
    assert not client.calls and listing.input_schema == schema
    assert listing.check_arguments({"filter": {"statusType": {"$neq": "started"}}}) is None


@pytest.mark.parametrize(
    "rule",
    [
        {"type": "array"},
        {"additionalProperties": False},
        {"additionalProperties": {"type": "string"}},
        {"properties": {"statusType": {"type": "string"}}},
        {"$ref": "#/other"},
        {"propertyNames": {"pattern": "^name$"}},
        {"oneOf": [{"type": "string"}]},
    ],
)
def test_issue_filter_omits_example_for_constrained_schemas(rule: dict[str, object]) -> None:
    definition = _definition(
        "ListIssues",
        description="See DescribeEntityTypes.",
        input_schema={"properties": {"filter": rule, "select": {}}},
    )
    tool = adapt_mcp_tool(server=_server(), tool=definition, client=ScriptedMcpClient())
    assert "$not" not in tool.description and "parentIssue" in tool.description


@pytest.mark.parametrize(
    ("selected", "expected"),
    [
        ({"Team": {"states": True}, "Issue": {"states": True}}, True),
        ({"Issue": {"states": True}}, False),
        ({"Team": {"name": True}, "Issue": {"states": True}}, False),
        ({"team": {"states": True}}, False),
        ({"Team": ["states"]}, False),
        ({"Team": {"child": {"states": True}}}, False),
    ],
)
def test_entity_selection_requires_exact_type_and_field(
    tmp_path: Path, selected: object, expected: bool
) -> None:
    message = (
        "Invalid selection:\n- 'Team' has no field 'states'. "
        "Available fields: id, private_field, issueStates, gitAutomationStates"
    )
    client = ScriptedMcpClient(
        CallToolResult(isError=True, content=[TextContent(type="text", text=message)])
    )
    target = adapt_mcp_tool(server=_server(), tool=_definition("RetrieveEntities"), client=client)
    ctx = ToolContext(cwd=tmp_path)
    with pytest.raises(ToolError) as caught:
        anyio.run(target.run, {"selectByType": selected}, ctx)
    assert len(client.calls) == 1
    if not expected:
        assert caught.value.failure_code is None and caught.value.recovery_hint is None
        return
    hint = caught.value.recovery_hint or ""
    assert caught.value.failure_code == "invalid_arguments"
    assert "selectByType.Team.states" in hint and "issueStates" in hint
    assert "private_field" not in hint and "gitAutomationStates" not in hint
    assert ctx.mcp_schema_memory.for_tool(target) == (hint,)


@pytest.mark.parametrize("reference", ["See DescribeEntityTypes.", "Select fields by entity."])
def test_team_schema_guidance_is_scoped_and_refreshes(tmp_path: Path, reference: str) -> None:
    from wisp.mcp.discovery import McpCatalog, McpDescribeTool

    definition = """type Team = {
  properties: {
    issueStates: EntityList<WorkflowState, "list">;
  };
};"""
    client = ScriptedMcpClient(
        CallToolResult(
            content=[TextContent(type="text", text="schema")],
            structuredContent={"entityTypes": [{"name": "Team", "definition": definition}]},
        )
    )
    reader = adapt_mcp_tool(
        server=_server(), tool=_definition("DescribeEntityTypes"), client=client
    )
    schema = {"properties": {"selectByType": {"description": reference}}}

    def retrieve(connection: ScriptedMcpClient) -> McpTool:
        return adapt_mcp_tool(
            server=_server(),
            tool=_definition("RetrieveEntities", input_schema=schema),
            client=connection,
        )

    ctx = ToolContext(cwd=tmp_path)

    def describe(target: McpTool, *others: McpTool) -> str:
        tool = McpDescribeTool(McpCatalog.from_tools([target, *others]))
        return anyio.run(tool.run, {"name": target.name}, ctx).text

    target = retrieve(client)
    assert "selectByType.Team.issueStates" not in describe(target, reader)
    anyio.run(reader.run, {"types": ["Issue"]}, ctx)
    assert "issueStates" not in describe(target, reader)
    anyio.run(reader.run, {"types": ["Team"]}, ctx)
    assert "selectByType.Team.issueStates" in describe(target, reader)
    assert "issueStates" not in describe(target)
    assert "issueStates" not in describe(retrieve(ScriptedMcpClient()), reader)
    client.result = CallToolResult(content=[TextContent(type="text", text="changed")])
    anyio.run(reader.run, {"types": ["Issue"]}, ctx)
    assert "issueStates" in describe(target, reader)
    anyio.run(reader.run, {"types": ["Team"]}, ctx)
    assert "issueStates" not in describe(target, reader)

    other = definition.replace("Team", "Other")
    unrelated = "type Team = {\n  properties: {\n    id: string;\n  };\n};\n" + other
    client.result = CallToolResult(
        content=[TextContent(type="text", text="schema")],
        structuredContent={"entityTypes": [{"name": "Team", "definition": unrelated}]},
    )
    anyio.run(reader.run, {"types": ["Team"]}, ctx)
    assert "issueStates" not in describe(target, reader)


def test_entity_selection_requires_exact_replacement() -> None:
    from wisp.mcp.validation import validation_hint

    hint = validation_hint(
        "Invalid selection:\n- 'Team' has no field 'states'. Available fields: issueStatesArchive",
        {"selectByType": {"Team": {"states": True}}},
    )
    assert hint and "selectByType.Team.states" in hint and "issueStates" not in hint
