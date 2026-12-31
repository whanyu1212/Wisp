"""The on-demand MCP catalog and its search and describe tools (`wisp.mcp.discovery`)."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from types import MappingProxyType

import anyio
import pytest

from wisp.mcp.discovery import (
    McpCatalog,
    McpDescribeTool,
    McpSearchTool,
    catalog_guidance,
    check_proxied_arguments,
)
from wisp.tool_types import ToolSafety
from wisp.tools.base import ToolArguments, ToolInputSchema
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError, ToolResult


@dataclass
class _Tool:
    remote_name: str
    summary: str
    server_name: str = "inventory"
    safety: ToolSafety = "read"
    output_schema: Mapping[str, object] | None = None
    input_schema: ToolInputSchema = field(
        default_factory=lambda: {
            "type": "object",
            "properties": {"sku": {"type": "string"}, "count": {"type": ["integer", "null"]}},
            "required": ["sku"],
        }
    )

    @property
    def name(self) -> str:
        return f"mcp__{self.server_name}__{self.remote_name}"

    @property
    def description(self) -> str:
        return f"MCP server {self.server_name}: {self.summary}\nMore detail."

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        return ToolResult(text="ran")


def _catalog(*, connected: bool = True) -> McpCatalog:
    return McpCatalog.from_tools(
        [
            _Tool("get_stock_level", "Units on hand right now."),
            _Tool("get_reorder_policy", "The reorder point that triggers a purchase order."),
            _Tool("get_invoice", "Look up an invoice.", server_name="billing"),
        ],
        connected=lambda server: connected or server != "billing",
    )


def _search(catalog: McpCatalog, tmp_path: Path, **arguments: object) -> str:
    result = anyio.run(lambda: McpSearchTool(catalog).run(arguments, ToolContext(cwd=tmp_path)))
    return result.text


def test_search_ranks_name_matches_first(tmp_path: Path) -> None:
    text = _search(_catalog(), tmp_path, query="reorder point")

    lines = text.splitlines()
    assert lines[1].startswith("- mcp__inventory__get_reorder_policy (inventory): The reorder")
    assert "Parameters: sku*, count" in lines[1]
    assert "More detail" not in text and "MCP server" not in text


def test_search_lists_servers_for_empty_query(tmp_path: Path) -> None:
    assert _search(_catalog(), tmp_path, query=" ") == (
        "MCP servers in this run:\n- inventory: 2 tools\n- billing: 1 tool"
    )


def test_search_flags_disconnected_server(tmp_path: Path) -> None:
    assert "[server disconnected]" in _search(_catalog(connected=False), tmp_path, query="invoice")


@pytest.mark.parametrize("limit", [0, 21, True, "3"])
def test_search_rejects_bad_limit(tmp_path: Path, limit: object) -> None:
    with pytest.raises(ToolError, match="limit"):
        _search(_catalog(), tmp_path, query="stock", limit=limit)


def test_describe_returns_schema(tmp_path: Path) -> None:
    describe = McpDescribeTool(_catalog())
    context = ToolContext(cwd=tmp_path)

    text = anyio.run(lambda: describe.run({"name": "mcp__billing__get_invoice"}, context)).text

    assert text.startswith("mcp__billing__get_invoice (server billing)")
    assert '"required":["sku"]' in text
    assert "Output schema" not in text
    with pytest.raises(ToolError) as error:
        anyio.run(lambda: describe.run({"name": "bash"}, context))
    assert error.value.failure_code == "unknown_tool"


@pytest.mark.parametrize(
    ("output_schema", "receives"),
    [
        (
            {"type": "object", "properties": {"total": {"type": "number"}}},
            "receives a dict: total, not text.",
        ),
        (
            {
                "type": "object",
                "properties": {"result": {"type": "string"}},
                "required": ["result"],
            },
            "receives its text.",
        ),
        (
            {
                "type": "object",
                "properties": {"result": {"type": "array", "items": {"type": "integer"}}},
                "required": ["result"],
            },
            "receives the `result` value: list[int].",
        ),
    ],
    ids=["dict", "wrapped-string", "wrapped-list"],
)
def test_describe_shows_output_schema(
    tmp_path: Path, output_schema: dict[str, object], receives: str
) -> None:
    """A script receives a tool's structured result, so describing it says what comes back."""

    tool = _Tool("get_order", "Look up an order.")
    tool.output_schema = output_schema
    describe = McpDescribeTool(McpCatalog.from_tools([tool]))

    text = anyio.run(lambda: describe.run({"name": tool.name}, ToolContext(cwd=tmp_path))).text

    *_, schema_line, receives_line = text.splitlines()
    assert json.loads(schema_line.removeprefix("Output schema: ")) == output_schema
    assert receives_line.endswith(receives)


@pytest.mark.parametrize(
    ("arguments", "problem"),
    [
        ({"sku": "A-1"}, None),
        ({"sku": 1172, "count": "3"}, None),
        ({"sku": "A-1", "extra": object()}, None),
        ({}, "needs sku"),
        (["A-1"], "must be an object"),
    ],
    ids=["ok", "types-left-to-server", "unknown-key", "missing", "not-object"],
)
def test_proxied_arguments_checked_lightly(arguments: object, problem: str | None) -> None:
    entry = _catalog().entries[0]

    found = check_proxied_arguments(entry, arguments)

    assert found == problem if problem is None else problem in (found or "")


def test_guidance_names_servers() -> None:
    assert catalog_guidance(_catalog()) == (
        "MCP servers, found with mcp_search and run with mcp_call: "
        "inventory (2 tools), billing (1 tool)."
    )
    assert catalog_guidance(McpCatalog()) == ""


def test_search_matches_hyphenated_server(tmp_path: Path) -> None:
    catalog = McpCatalog.from_tools(
        [_Tool("list", "List rows.", server_name="my-db"), _Tool("list", "List items.")]
    )

    assert (
        _search(catalog, tmp_path, query="db list")
        .splitlines()[1]
        .startswith("- mcp__my-db__list (my-db)")
    )


def test_split_names_and_multiline_descriptions_in_both_catalogs(tmp_path: Path) -> None:
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolSearchTool

    listing = _Tool("ListIssues", "\n    List issues from a view.", "tracker")
    tools = [
        _Tool("list_runs", "List runs.", "runner"),
        listing,
        _Tool("ListIssueLabels", "Labels", "tracker"),
    ]
    catalog = McpCatalog.from_tools(tools)
    scripts = ToolCatalog(tuple(DiscoveryEntry(t, "mcp:" + t.server_name) for t in tools))
    for query in ("tracker list issues", "ListIssues", "tracker list_issues"):
        assert catalog.search(query, limit=1)[0].name == listing.name
        assert scripts.search(query)[0].name == listing.name
    assert "List issues from a view." in _search(catalog, tmp_path, query="tracker issues")
    result = anyio.run(
        lambda: ToolSearchTool(scripts).run({"query": "tracker issues"}, ToolContext(cwd=tmp_path))
    )
    assert json.loads(result.text)["tools"][0]["summary"] == "List issues from a view."


def test_related_schema_guidance_is_scoped_and_comes_before_large_schema(tmp_path: Path) -> None:
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolDescribeTool

    listing = _Tool(
        "ListIssues",
        "List issues.",
        "issues",
        input_schema={
            "properties": {
                "filter": {"type": "object"},
                "select": {"description": "Use DescribeEntityTypes."},
            }
        },
    )
    schema = _Tool("DescribeEntityTypes", "Describe fields.", "issues")
    unrelated = _Tool("DescribeEntityTypes", "Describe fields.", "other")
    context = ToolContext(cwd=tmp_path)

    def describe(catalog: McpCatalog) -> str:
        return anyio.run(lambda: McpDescribeTool(catalog).run({"name": listing.name}, context)).text

    lookup = _Tool(
        "RetrieveEntities", "Retrieve entities by ID.\nSupported types include Issue.", "issues"
    )
    invoices = _Tool("RetrieveInvoices", "Retrieve invoices by ID.", "issues")
    catalog = McpCatalog.from_tools([listing, schema, unrelated, lookup, invoices])
    text = describe(catalog)
    assert text.index(schema.name) < text.index("Input schema")
    assert lookup.name in text
    assert invoices.name not in text
    assert unrelated.name not in text
    assert schema.name not in describe(McpCatalog.from_tools([listing, unrelated]))
    assert schema.name not in describe(
        McpCatalog.from_tools([listing, schema], connected=lambda _: False)
    )
    assert schema.name in _search(catalog, tmp_path, query="ListIssues", limit=1)
    scripts = ToolCatalog(
        tuple(DiscoveryEntry(t, "mcp:" + t.server_name) for t in (listing, schema, unrelated))
    )
    result = anyio.run(lambda: ToolDescribeTool(scripts).run({"name": listing.name}, context))
    assert schema.name in json.loads(result.text)["guidelines"][0]
    assert unrelated.name not in result.text


def test_lookup_and_repeated_name_tokens() -> None:
    tools = [
        _Tool("SuggestIssueProperties", "Get issue suggestions."),
        _Tool("SearchEntities", "Search text."),
        _Tool("RetrieveEntities", "Retrieve entities by ID.\nSupported types include Issue."),
        _Tool("UpdateProject", "Edit project."),
        _Tool("UpdateProjectUpdate", "Edit project update."),
        _Tool("DescribeEntityTypes", "Describe fields and filters."),
    ]
    catalog = McpCatalog.from_tools(tools)
    for query in ("issue fields", "filter operators", "inventory issue schema"):
        assert catalog.search(query, limit=1)[0].name == tools[5].name
    for query in ("GetIssue", "ReadEntities", "inventory issues by id"):
        assert catalog.search(query, limit=1)[0].name == tools[2].name
    assert catalog.search("inventory update project update", limit=1)[0].name == tools[4].name


def test_exact_callable_wins_over_another_servers_remote_name() -> None:
    listing = _Tool("ListIssues", "List issues.", "tracker")
    shadow = _Tool(listing.name, "Other.", "other")
    catalog = McpCatalog.from_tools([shadow, listing])
    assert catalog.search(listing.name, limit=1)[0].name == listing.name


@pytest.mark.parametrize("budget", [360, 407, 408, 409, 410])
def test_schema_guidance_yields_to_search_budget(tmp_path: Path, budget: int) -> None:
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolSearchTool

    tools = [
        _Tool("ListIssues", "Use DescribeEntityTypes."),
        _Tool("DescribeEntityTypes", "Fields."),
    ]
    scripts = ToolCatalog(tuple(DiscoveryEntry(t, "mcp:inventory") for t in tools))
    result = anyio.run(
        lambda: ToolSearchTool(scripts).run(
            {"query": "ListIssues", "limit": 1}, ToolContext(cwd=tmp_path, max_output_bytes=budget)
        )
    )
    assert json.loads(result.text)["tools"][0]["name"] == tools[0].name


@pytest.mark.parametrize("proxy", [False, True])
def test_array_preview_is_scoped_to_named_scripts(tmp_path: Path, proxy: bool) -> None:
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolDescribeTool

    keys = [f"workflow_field_{i}" for i in range(8)]
    row = {"type": "object", "required": keys, "properties": dict.fromkeys(keys, {})}
    schema = {
        "type": "object",
        "properties": {"workflow_runs": {"type": "array", "items": row}},
        "required": ["workflow_runs"],
    }
    tool = _Tool("get-runs" if proxy else "get_runs", "List runs.", output_schema=schema)
    ctx = ToolContext(cwd=tmp_path)
    args = {"name": tool.name}
    direct = McpDescribeTool(McpCatalog.from_tools([tool]))
    entry = DiscoveryEntry(tool, "mcp:inventory", invocation="mcp_call" if proxy else "function")
    script = ToolDescribeTool(ToolCatalog((entry,)))
    short = anyio.run(direct.run, args, ToolContext(cwd=tmp_path, max_output_bytes=260))
    assert short.truncated
    for text in (
        short.text,
        anyio.run(direct.run, args, ctx).text,
        json.loads(anyio.run(script.run, args, ctx).text)["script_receives"],
    ):
        assert ('data["workflow_runs"][:3]' in text) == (not proxy)
        assert ("receives a dict: workflow_runs" in text) == (not proxy)
        if proxy:
            assert "mcp_call" in text and "text" in text


@pytest.mark.parametrize("proxy", [False, True])
def test_text_only_discovery_agrees_before_invocation(tmp_path: Path, proxy: bool) -> None:
    from wisp.tools.codemode.discovery import DiscoveryEntry, ToolCatalog, ToolDescribeTool

    tool = _Tool("list-issues" if proxy else "list_issues", "List issues.")
    mcp = McpDescribeTool(McpCatalog.from_tools([tool]))
    entry = DiscoveryEntry(tool, "mcp:inventory", invocation="mcp_call" if proxy else "function")
    reader = ToolDescribeTool(ToolCatalog((entry,)))
    args = {"name": tool.name}
    ctx = ToolContext(cwd=tmp_path)
    direct = anyio.run(mcp.run, args, ctx).text
    detail = json.loads(anyio.run(reader.run, args, ctx).text)
    assert detail["result_type"] == "text" and detail["output_schema"] is None
    for text in (direct, detail["script_receives"]):
        assert "no output schema" in text and "json.loads" in text
        assert ("mcp_call" in text) == proxy


def test_describe_preserves_read_only_output_schema(tmp_path: Path) -> None:
    schema = MappingProxyType({"type": "object", "properties": {"count": {"type": "integer"}}})
    tool = _Tool("list_orders", "List orders.", output_schema=schema)
    reader = McpDescribeTool(McpCatalog.from_tools([tool]))
    text = anyio.run(reader.run, {"name": tool.name}, ToolContext(cwd=tmp_path)).text
    assert "receives a dict: count" in text
    assert "no output schema" not in text


def test_mcp_describe_and_mcp_call_suggest_close_catalog_names(tmp_path: Path) -> None:
    from wisp.coding.tool_execution import ConfiguredToolExecutor
    from wisp.mcp.discovery import MCP_CALL
    from wisp.providers.events import ToolCall
    from wisp.runtime.registry import ToolRegistry
    from wisp.tools.approval import ToolApprovalPolicy
    from wisp.tools.policy import ToolPolicy

    tools = [
        _Tool("get_issues", "Get issues.", server_name="db"),
        _Tool("get_prs", "Get PRs.", server_name="db"),
        _Tool("get_branches", "Get branches.", server_name="db"),
        _Tool("get_commits", "Get commits.", server_name="db"),
    ]
    catalog = McpCatalog.from_tools(tools)
    describe = McpDescribeTool(catalog)
    with pytest.raises(ToolError) as exc:
        anyio.run(describe.run, {"name": "mcp__db__get_comits"}, ToolContext(cwd=tmp_path))
    assert exc.value.failure_code == "unknown_tool"
    assert exc.value.recovery_hint and "mcp__db__get_commits" in exc.value.recovery_hint

    restricted_policy = ToolPolicy.allow_tool_names({"mcp__db__get_issues"})
    restricted_describe = McpDescribeTool(catalog, allowed=restricted_policy.allows)
    with pytest.raises(ToolError) as denied_desc:
        anyio.run(
            restricted_describe.run, {"name": "mcp__db__get_comits"}, ToolContext(cwd=tmp_path)
        )
    assert denied_desc.value.recovery_hint is not None
    assert "mcp__db__get_issues" in denied_desc.value.recovery_hint
    assert "mcp__db__get_commits" not in denied_desc.value.recovery_hint

    registry = ToolRegistry()
    for tool in tools:
        registry.register(tool)
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path),
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_catalog=catalog,
    )

    async def call_typo() -> object:
        events = [
            event
            async for event in executor.execute(
                ToolCall(
                    call_id="c1",
                    name=MCP_CALL,
                    arguments={"name": "mcp__db__get_comits", "arguments": {}},
                )
            )
        ]
        return events[-1]

    ended = anyio.run(call_typo)
    assert ended.is_error and ended.failure_code == "unknown_tool"
    assert ended.recovery_hint and "mcp__db__get_commits" in ended.recovery_hint

    # Policy-denied tools in the catalog must never be suggested by mcp_call.
    restricted_executor = ConfiguredToolExecutor(
        registry=registry,
        context=ToolContext(cwd=tmp_path),
        policy=restricted_policy,
        approval_policy=ToolApprovalPolicy.approve_all(),
        mcp_catalog=catalog,
    )

    async def call_denied_typo() -> object:
        events = [
            event
            async for event in restricted_executor.execute(
                ToolCall(
                    call_id="c2",
                    name=MCP_CALL,
                    arguments={"name": "mcp__db__get_comits", "arguments": {}},
                )
            )
        ]
        return events[-1]

    restricted = anyio.run(call_denied_typo)
    assert restricted.is_error and restricted.failure_code == "unknown_tool"
    assert restricted.recovery_hint is not None
    assert "mcp__db__get_issues" in restricted.recovery_hint
    assert "mcp__db__get_commits" not in restricted.recovery_hint
