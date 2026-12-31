"""Unified discovery preserves callable contracts within bounded JSON replies."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path
from types import MappingProxyType

import pytest

from tests.tools.support import run_tool
from wisp.tool_types import ToolSafety
from wisp.tools.base import ToolArguments
from wisp.tools.codemode.discovery import (
    DISCOVERY_TOOL_NAMES,
    MAX_DISCOVERY_BYTES,
    DiscoveryEntry,
    ToolCatalog,
    ToolDescribeTool,
    ToolSearchTool,
    discovery_tools,
)
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError, ToolResult


@dataclass
class CatalogTool:
    name: str
    description: str = "Read project files."
    input_schema: dict[str, object] = field(
        default_factory=lambda: {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        }
    )
    output_schema: dict[str, object] | None = None
    safety: ToolSafety = "read"

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        raise AssertionError("Discovery must never execute a catalog tool")


def _context(tmp_path: Path, budget: int = MAX_DISCOVERY_BYTES) -> ToolContext:
    return ToolContext(cwd=tmp_path, max_output_bytes=budget, max_output_lines=1)


def _payload(tool: object, arguments: dict[str, object], context: ToolContext) -> dict[str, object]:
    result = run_tool(tool, arguments, context)
    payload = json.loads(result.text)
    assert isinstance(payload, dict)
    assert payload == result.structured
    assert len(result.text.encode("utf-8")) <= min(context.max_output_bytes, MAX_DISCOVERY_BYTES)
    assert len(result.text.splitlines()) == 1
    return payload


def test_enumerates_filtered_catalog(tmp_path: Path) -> None:
    catalog = ToolCatalog(
        (
            DiscoveryEntry(CatalogTool("read_file"), "builtin"),
            DiscoveryEntry(
                CatalogTool("mcp_docs_read_file"),
                "mcp:docs",
                requires_confirmation=True,
                connected=False,
            ),
        )
    )
    tools = discovery_tools(catalog)
    assert tuple(tool.name for tool in tools) == DISCOVERY_TOOL_NAMES
    assert all(tool.safety == "read" for tool in tools)
    payload = _payload(tools[0], {"query": ""}, _context(tmp_path))
    assert payload == {
        "tools": [
            {
                "name": "read_file",
                "callable_name": "read_file",
                "invocation": "function",
                "namespace": "builtin",
                "safety": "read",
                "requires_confirmation": False,
                "connected": True,
                "summary": "Read project files.",
            },
            {
                "name": "mcp_docs_read_file",
                "callable_name": "mcp_docs_read_file",
                "invocation": "function",
                "namespace": "mcp:docs",
                "safety": "read",
                "requires_confirmation": True,
                "connected": False,
                "summary": "Read project files.",
            },
        ],
        "total_matches": 2,
        "next_offset": None,
    }
    # A denied tool is absent because only the owner's already filtered entries
    # are accepted. Discovery has no fallback registry to search.
    assert catalog.get("denied_tool") is None
    assert _payload(tools[0], {"query": "denied_tool"}, _context(tmp_path))["tools"] == []


def test_ranks_and_pages_stably(tmp_path: Path) -> None:
    entries = tuple(
        DiscoveryEntry(CatalogTool(f"read_{index}", "Find files"), "builtin")
        for index in range(1000)
    )
    catalog = ToolCatalog((DiscoveryEntry(CatalogTool("other", "read"), "builtin"), *entries))
    search = ToolSearchTool(catalog)
    first = _payload(search, {"query": "read", "limit": 2}, _context(tmp_path))
    second = _payload(search, {"query": "read", "limit": 2, "offset": 2}, _context(tmp_path))
    assert [entry["name"] for entry in first["tools"]] == ["read_0", "read_1"]
    assert [entry["name"] for entry in second["tools"]] == ["read_2", "read_3"]
    assert first["total_matches"] == 1001
    assert first["next_offset"] == 2
    assert "input_schema" not in first["tools"][0]


@pytest.mark.parametrize(
    ("name", "query"),
    [("读取", "读取"), ("读取", "读"), ("résumé", "RÉSUMÉ"), ("straße", "STRASSE")],
)
def test_searches_unicode_names(tmp_path: Path, name: str, query: str) -> None:
    catalog = ToolCatalog((DiscoveryEntry(CatalogTool(name), "builtin"),))
    payload = _payload(ToolSearchTool(catalog), {"query": query}, _context(tmp_path))
    assert [entry["name"] for entry in payload["tools"]] == [name]


def test_duplicate_names_rejected() -> None:
    with pytest.raises(ValueError, match="Duplicate discovery tool name: read"):
        ToolCatalog(
            (
                DiscoveryEntry(CatalogTool("read"), "builtin"),
                DiscoveryEntry(CatalogTool("read"), "mcp:docs"),
            )
        )


@pytest.mark.parametrize(
    ("schema", "kind", "receives"),
    [
        (None, "text", "receives its text"),
        (
            {"type": "object", "properties": {"id": {"type": "integer"}}},
            "dict",
            "receives a dict: id",
        ),
        (
            {
                "type": "object",
                "properties": {"result": {"type": "array", "items": {"type": "integer"}}},
                "required": ["result"],
            },
            "unwrapped",
            "receives the `result` value: list[int]",
        ),
        (
            {
                "type": "object",
                "properties": {"result": {"type": "string"}},
                "required": ["result"],
            },
            "text",
            "receives its text",
        ),
    ],
)
def test_describes_script_returns(
    tmp_path: Path, schema: dict[str, object] | None, kind: str, receives: str
) -> None:
    tool = CatalogTool("read", output_schema=schema)
    entry = DiscoveryEntry(tool, "mcp:docs", ("Read before writing.",), True, False)
    payload = _payload(
        ToolDescribeTool(ToolCatalog((entry,))), {"name": "read"}, _context(tmp_path)
    )
    assert payload["input_schema"] == tool.input_schema
    assert payload["callable_name"] == "read"
    assert payload["invocation"] == "function"
    assert payload["output_schema"] == schema
    assert payload["result_type"] == kind
    assert receives in payload["script_receives"]
    assert payload["guidelines"] == ["Read before writing."]
    assert payload["requires_confirmation"] is True
    assert payload["connected"] is False
    assert payload["omitted_fields"] == {}


@pytest.mark.parametrize(
    "output_schema",
    [
        {"type": "object", "properties": {"id": {"type": "integer"}}},
        {
            "type": "object",
            "properties": {"result": {"type": "array", "items": {"type": "integer"}}},
            "required": ["result"],
        },
    ],
)
def test_proxy_contract_returns_text(tmp_path: Path, output_schema: dict[str, object]) -> None:
    tool = CatalogTool("mcp_docs_9-read", output_schema=output_schema)
    entry = DiscoveryEntry(tool, "mcp:docs", invocation="mcp_call")
    catalog = ToolCatalog((entry,))
    search = _payload(ToolSearchTool(catalog), {"query": tool.name}, _context(tmp_path))
    assert search["tools"][0]["name"] == tool.name
    assert search["tools"][0]["callable_name"] == "mcp_call"
    assert search["tools"][0]["invocation"] == "mcp_call"
    describe = _payload(ToolDescribeTool(catalog), {"name": tool.name}, _context(tmp_path))
    assert describe["name"] == tool.name
    assert describe["callable_name"] == "mcp_call"
    assert describe["invocation"] == "mcp_call"
    assert describe["required_args"] == ["path"]
    assert describe["input_schema"] == tool.input_schema
    assert describe["output_schema"] == output_schema
    assert describe["result_type"] == "text"
    assert "mcp_call(name=the exact tool name, arguments={...})" in describe["script_receives"]
    assert "receives the wrapper's text" in describe["script_receives"]
    assert describe["omitted_fields"] == {}


@pytest.mark.parametrize(
    ("schema", "required", "optional"),
    [
        ({"type": "object", "properties": {"path": {}}}, [], ["path"]),
        ({"type": "object"}, [], []),
        ({"type": "object", "properties": {"a": {}, "b": {}}, "required": ["b"]}, ["b"], ["a"]),
        ({}, None, None),
        ({"type": "object", "required": [["legacy"]]}, None, None),
        ({"type": "object", "oneOf": [{"required": ["id"]}]}, None, None),
    ],
)
def test_argument_summary_preserves_raw_schema(
    tmp_path: Path,
    schema: dict[str, object],
    required: list[str] | None,
    optional: list[str] | None,
) -> None:
    original = json.dumps(schema)
    entry = DiscoveryEntry(CatalogTool("ls", input_schema=schema), "builtin")
    search, describe = discovery_tools(ToolCatalog((entry,)))
    ctx = _context(tmp_path)
    hit = _payload(search, {"query": "ls"}, ctx)["tools"][0]["details"]
    detail = _payload(describe, {"name": "ls"}, ctx)
    for record in (hit, detail):
        assert record["required_args"] == required
        assert record["optional_args"] == optional
        assert record["input_schema"] == json.loads(original)
    assert json.dumps(schema) == original


def test_real_ls_has_no_required_parameters(tmp_path: Path) -> None:
    from wisp.tools.search.tools import LsTool

    entry = DiscoveryEntry(LsTool(), "builtin")
    _, describe = discovery_tools(ToolCatalog((entry,)))
    detail = _payload(describe, {"name": "ls"}, _context(tmp_path))
    assert detail["required_args"] == []
    assert detail["optional_args"] == ["path", "all"]
    assert "required" not in detail["input_schema"]
    compact = _payload(describe, {"name": "ls"}, _context(tmp_path, 450))
    assert compact["required_args"] == []
    assert compact["optional_args"] == ["path", "all"]
    assert compact["output_schema"] is None
    assert "input_schema" in compact["omitted_fields"]


def test_large_argument_lists_remain_navigable(tmp_path: Path) -> None:
    names = ["x" * 2000, "y" * 2000]
    schema = {"type": "object", "properties": dict.fromkeys(names, {}), "required": names[:1]}
    entry = DiscoveryEntry(CatalogTool("wide", input_schema=schema), "builtin")
    _, describe = discovery_tools(ToolCatalog((entry,)))
    detail = _payload(describe, {"name": "wide"}, _context(tmp_path, 1024))
    assert detail["required_args"] is None
    assert detail["optional_args"] is None
    assert detail["omitted_fields"]["input_schema"]["schema_path"] == "/input_schema"


def test_large_fields_are_explicit(tmp_path: Path) -> None:
    schema: dict[str, object] = {"type": "object", "description": "行" * 30_000}
    entry = DiscoveryEntry(CatalogTool("read", "行" * 30_000, schema), "builtin", ("行" * 30_000,))
    describe = ToolDescribeTool(ToolCatalog((entry,)))
    payload = _payload(describe, {"name": "read"}, _context(tmp_path, 1024))
    assert "input_schema" not in payload
    assert payload["omitted_fields"]["input_schema"] == {
        "schema_path": "/input_schema",
        "size_bytes": len(json.dumps(schema, ensure_ascii=False, separators=(",", ":")).encode()),
    }
    assert "description" in payload["omitted_fields"]
    assert "guidelines" in payload["omitted_fields"]
    search = _payload(
        ToolSearchTool(ToolCatalog((entry,))), {"query": ""}, _context(tmp_path, 1024)
    )
    assert search["tools"][0]["summary_omitted_chars"] > 0


def test_nested_schema_paging(tmp_path: Path) -> None:
    fields = {
        f"field/{index}~": {"type": "string", "description": "行" * 500} for index in range(8)
    }
    schema: dict[str, object] = {"type": "object", "properties": fields}
    describe = ToolDescribeTool(
        ToolCatalog((DiscoveryEntry(CatalogTool("read", input_schema=schema), "builtin"),))
    )
    context = _context(tmp_path, 900)
    root = _payload(describe, {"name": "read", "schema_path": "/input_schema"}, context)
    assert root["schema_kind"] == "object"
    assert root["schema_items"][1]["path"] == "/input_schema/properties"
    assert root["schema_items"][1]["omitted"] is True
    page = _payload(
        describe, {"name": "read", "schema_path": "/input_schema/properties", "limit": 2}, context
    )
    assert page["next_offset"] == 2
    assert page["total_items"] == 8
    assert [item["path"] for item in page["schema_items"]] == [
        "/input_schema/properties/field~10~0",
        "/input_schema/properties/field~11~0",
    ]
    next_page = _payload(
        describe,
        {"name": "read", "schema_path": "/input_schema/properties", "limit": 2, "offset": 2},
        context,
    )
    assert next_page["schema_items"][0]["path"] == "/input_schema/properties/field~12~0"
    leaf = _payload(
        describe,
        {"name": "read", "schema_path": "/input_schema/properties/field~10~0/type"},
        context,
    )
    assert leaf["schema_value"] == "string"
    scalar = _payload(
        describe,
        {"name": "read", "schema_path": "/input_schema/properties/field~10~0/description"},
        context,
    )
    assert scalar["omitted"] is True
    assert scalar["size_bytes"] == 1502


@pytest.mark.parametrize(
    ("tool_type", "arguments"),
    [
        (ToolSearchTool, {}),
        (ToolSearchTool, {"query": False}),
        (ToolSearchTool, {"query": "", "limit": True}),
        (ToolSearchTool, {"query": "", "limit": 21}),
        (ToolSearchTool, {"query": "", "offset": -1}),
        (ToolSearchTool, {"query": "", "extra": 1}),
        (ToolDescribeTool, {"name": False}),
        (ToolDescribeTool, {"name": "read", "schema_path": 1}),
        (ToolDescribeTool, {"name": "read", "schema_path": "/input_schema/~9"}),
        (ToolDescribeTool, {"name": "read", "schema_path": "/wrong"}),
        (ToolDescribeTool, {"name": "read", "schema_path": "/input_schema/missing"}),
        (ToolDescribeTool, {"name": "read", "offset": 0}),
    ],
)
def test_malformed_arguments_fail(
    tmp_path: Path,
    tool_type: type[ToolSearchTool] | type[ToolDescribeTool],
    arguments: dict[str, object],
) -> None:
    catalog = ToolCatalog((DiscoveryEntry(CatalogTool("read"), "builtin"),))
    with pytest.raises(ToolError) as error:
        run_tool(tool_type(catalog), arguments, _context(tmp_path))
    assert error.value.failure_code == "invalid_arguments"


def test_script_guide_obeys_budget_and_takes_only_name(tmp_path: Path) -> None:
    describe = ToolDescribeTool(ToolCatalog())
    args = {"name": "codemode"}
    with pytest.raises(ToolError, match="budget"):
        run_tool(describe, args, _context(tmp_path, 64))
    for extra in ({"offset": 1}, {"schema_path": "/input_schema"}, {"limit": 3}):
        with pytest.raises(ToolError, match="name='codemode'"):
            run_tool(describe, {**args, **extra}, _context(tmp_path))


def test_unknown_name_is_clear(tmp_path: Path) -> None:
    with pytest.raises(ToolError) as error:
        run_tool(ToolDescribeTool(ToolCatalog()), {"name": "missing"}, _context(tmp_path))
    assert error.value.failure_code == "unknown_tool"
    assert error.value.recovery_hint == "Find the callable name with tool_search."


def test_optional_schema_matches_script(tmp_path: Path) -> None:
    tool = CatalogTool("read")
    # Third-party tools may expose unrelated metadata under this optional name.
    tool.output_schema = "not a schema"  # type: ignore[assignment]
    describe = ToolDescribeTool(ToolCatalog((DiscoveryEntry(tool, "builtin"),)))
    payload = _payload(describe, {"name": "read"}, _context(tmp_path))
    assert payload["output_schema"] is None
    assert payload["result_type"] == "text"


def test_unicode_separators_stay_json(tmp_path: Path) -> None:
    schema: dict[str, object] = {"description": "first\u0085second\u2028third\u2029last"}
    describe = ToolDescribeTool(
        ToolCatalog((DiscoveryEntry(CatalogTool("read", input_schema=schema), "builtin"),))
    )
    payload = _payload(describe, {"name": "read"}, _context(tmp_path))
    assert payload["input_schema"] == schema


def test_schema_array_paths(tmp_path: Path) -> None:
    schema: dict[str, object] = {"enum": ["first", "second", "行" * 1000]}
    describe = ToolDescribeTool(
        ToolCatalog((DiscoveryEntry(CatalogTool("read", input_schema=schema), "builtin"),))
    )
    payload = _payload(
        describe,
        {"name": "read", "schema_path": "/input_schema/enum", "limit": 2},
        _context(tmp_path, 600),
    )
    assert payload["schema_kind"] == "array"
    assert payload["schema_items"] == [
        {"path": "/input_schema/enum/0", "value": "first"},
        {"path": "/input_schema/enum/1", "value": "second"},
    ]
    assert payload["next_offset"] == 2
    leaf = _payload(
        describe, {"name": "read", "schema_path": "/input_schema/enum/1"}, _context(tmp_path)
    )
    assert leaf["schema_value"] == "second"
    for invalid_index in ("01", "-1", "9" * 5000):
        with pytest.raises(ToolError) as error:
            run_tool(
                describe,
                {"name": "read", "schema_path": "/input_schema/enum/" + invalid_index},
                _context(tmp_path),
            )
        assert error.value.failure_code == "invalid_arguments"


@pytest.mark.parametrize("budget", [0, 1, 40])
def test_tiny_budget_fails_clearly(tmp_path: Path, budget: int) -> None:
    catalog = ToolCatalog((DiscoveryEntry(CatalogTool("read", "行" * 1000), "builtin"),))
    with pytest.raises(ToolError, match="budget is too small"):
        run_tool(ToolSearchTool(catalog), {"query": ""}, _context(tmp_path, budget))


def test_large_search_pages_fit(tmp_path: Path) -> None:
    catalog = ToolCatalog(
        tuple(
            DiscoveryEntry(CatalogTool(f"tool_{index}", "行" * 2000), "builtin")
            for index in range(200)
        )
    )
    context = _context(tmp_path, 700)
    search = ToolSearchTool(catalog)
    names = []
    offset = 0
    while True:
        payload = _payload(search, {"query": "", "limit": 20, "offset": offset}, context)
        names.extend(entry["name"] for entry in payload["tools"])
        if payload["next_offset"] is None:
            break
        assert payload["next_offset"] > offset
        offset = payload["next_offset"]
    assert names == [f"tool_{index}" for index in range(200)]


@pytest.mark.parametrize("proxy", [True, False])
def test_compact_search_details_match_describe(tmp_path: Path, proxy: bool) -> None:
    tool = CatalogTool(
        "get-items" if proxy else "get_items",
        output_schema={
            "type": "object",
            "properties": {"items": {"type": "array"}},
            "required": ["items"],
        },
    )
    entry = DiscoveryEntry(
        tool,
        "mcp:docs",
        ("Use scoped reads.",),
        True,
        invocation="mcp_call" if proxy else "function",
    )
    ctx = _context(tmp_path)
    ctx.mcp_schema_memory.remember(tool, "Review the selection.")
    search, describe = discovery_tools(ToolCatalog((entry,)))
    hit = _payload(search, {"query": "items"}, ctx)["tools"][0]
    detail = _payload(describe, {"name": tool.name}, ctx)
    assert hit["requires_confirmation"] is True
    for key in (
        "input_schema",
        "output_schema",
        "script_receives",
        "result_type",
        "guidelines",
        "description",
    ):
        assert hit["details"][key] == detail[key]
    assert hit["details"]["guidelines"] == ["Review the selection.", "Use scoped reads."]
    assert hit["details"]["result_type"] == ("text" if proxy else "dict")
    assert "details" not in _payload(search, {"query": ""}, ctx)["tools"][0]


@pytest.mark.parametrize("proxy", [False, True])
def test_large_search_match_keeps_the_script_result_shape(tmp_path: Path, proxy: bool) -> None:
    tool = CatalogTool(
        "list-runs" if proxy else "list_runs",
        input_schema={"description": "界" * 1500},
        output_schema={
            "type": "object",
            "$defs": {
                "Run": {
                    "type": "object",
                    "properties": {"commit": {"type": "string"}, "branch": {"type": "string"}},
                    "required": ["commit", "branch"],
                }
            },
            "properties": {"runs": {"type": "array", "items": {"$ref": "#/$defs/Run"}}},
            "required": ["runs"],
        },
    )
    entry = DiscoveryEntry(tool, "mcp:ci", invocation="mcp_call" if proxy else "function")
    search, describe = discovery_tools(ToolCatalog((entry,)))
    query = {"query": "runs"}
    hit = _payload(search, query, _context(tmp_path))["tools"][0]
    assert "details" not in hit
    detail = _payload(describe, {"name": tool.name}, _context(tmp_path))
    assert hit["script_receives"] == detail["script_receives"]
    assert ("commit, branch" in hit["script_receives"]) == (not proxy)
    if proxy:
        assert "wrapper's text" in hit["script_receives"]
        assert "data[" not in hit["script_receives"]
    else:
        assert 'data["runs"][:3]' in hit["script_receives"]

    # A preview cannot crowd out the actual search match.
    narrow = _context(tmp_path, 300)
    assert _payload(search, query, narrow) == _payload(search, {"query": ""}, narrow)


def test_item_keys_yield_to_full_details_and_narrow_descriptions(tmp_path: Path) -> None:
    keys = [
        "id",
        "name",
        "status",
        "project_id",
        "created_at",
        "updated_at",
        "owner_id",
        "issue_number",
        "title",
        "description",
    ]
    row = {
        "type": "object",
        "properties": dict.fromkeys(keys, {"type": "string"}),
        "required": keys,
    }
    schema = {
        "type": "object",
        "properties": {"rows": {"type": "array", "items": row}},
        "required": ["rows"],
    }
    tool = CatalogTool("list_rows", output_schema=schema)
    search, describe = discovery_tools(ToolCatalog((DiscoveryEntry(tool, "mcp:ci"),)))
    hit = _payload(search, {"query": "rows"}, _context(tmp_path))["tools"][0]
    narrow = _payload(describe, {"name": "list_rows"}, _context(tmp_path, 600))
    assert hit["details"]["output_schema"] == schema
    assert hit["details"]["input_schema"] == tool.input_schema
    assert 'data["rows"][:3]' in narrow["script_receives"]


def test_item_keys_cannot_displace_the_return_contract(tmp_path: Path) -> None:
    keys = ["k" * 38 + str(i) for i in range(12)]
    item = {"type": "object", "properties": dict.fromkeys(keys, {}), "required": keys}
    properties = {"rows": {"type": "array", "items": item}, **dict.fromkeys(keys, {})}
    tool = CatalogTool(
        "list_rows",
        input_schema={"description": "界" * 1500},
        output_schema={"properties": properties, "required": ["rows"]},
    )
    search = ToolSearchTool(ToolCatalog((DiscoveryEntry(tool, "mcp:ci"),)))
    hit = _payload(search, {"query": "rows"}, _context(tmp_path))["tools"][0]
    assert 'data["rows"][:3]' in hit["script_receives"]
    assert "item keys" not in hit["script_receives"]


def test_result_hint_fits_when_page_has_no_room_for_the_full_schema(tmp_path: Path) -> None:
    tool = CatalogTool("list_runs", output_schema={"properties": {"runs": {"type": "array"}}})
    search = ToolSearchTool(ToolCatalog((DiscoveryEntry(tool, "mcp:ci"),)))
    query = {"query": "runs"}
    full = _payload(search, query, _context(tmp_path))["tools"][0]
    compact = _payload(search, query, _context(tmp_path, 400))["tools"][0]
    assert "details" not in compact
    assert compact["script_receives"] == full["details"]["script_receives"]
    assert "a dict: runs" in compact["script_receives"]
    assert "data[" not in compact["script_receives"]  # Optional key.


def test_search_details_preserve_page_and_skip_large_schemas(tmp_path: Path) -> None:
    entries = tuple(DiscoveryEntry(CatalogTool(f"read_{i}"), "builtin") for i in range(6))
    search = ToolSearchTool(ToolCatalog(entries))
    wide = _payload(search, {"query": "read"}, _context(tmp_path))
    assert ["details" in hit for hit in wide["tools"]] == [True] * 3 + [False] * 3
    narrow = _context(tmp_path, 700)
    targeted = _payload(search, {"query": "read"}, narrow)
    assert targeted == _payload(search, {"query": ""}, narrow)
    assert targeted["next_offset"] == len(targeted["tools"])
    entries[0].tool.input_schema = {"description": "界" * 1500}
    wide = _payload(search, {"query": "read"}, _context(tmp_path))
    assert "details" not in wide["tools"][0]
    assert "details" in wide["tools"][1]


@pytest.mark.parametrize("value", [MappingProxyType({}), float("inf"), float("nan")])
def test_unserializable_search_details_do_not_hide_other_results(
    tmp_path: Path, value: object
) -> None:
    schema = {"type": "object", "properties": {"total": {"type": "number", "default": value}}}
    search = ToolSearchTool(
        ToolCatalog(
            (
                DiscoveryEntry(CatalogTool("read_one", output_schema=schema), "builtin"),
                DiscoveryEntry(CatalogTool("read_two"), "builtin"),
            )
        )
    )
    first, second = _payload(search, {"query": "read"}, _context(tmp_path))["tools"]
    assert first["name"] == "read_one" and "details" not in first
    assert second["name"] == "read_two" and second["details"]["result_type"] == "text"


@pytest.mark.parametrize("properties", [None, {}, {"fixed": {"type": "string"}}])
@pytest.mark.parametrize("additional", [True, {"type": "object"}, False])
def test_missing_map_field_explains_only_valid_paths(
    tmp_path: Path, properties: dict[str, object] | None, additional: object
) -> None:
    selection = {"type": "object", "additionalProperties": additional}
    if properties is not None:
        selection["properties"] = properties
    tool = CatalogTool("lookup", input_schema={"properties": {"select/by~type": selection}})
    reader = ToolDescribeTool(ToolCatalog((DiscoveryEntry(tool, "mcp:db"),)))
    parent = "/input_schema/properties/select~1by~0type"
    with pytest.raises(ToolError) as raised:
        run_tool(
            reader,
            {"name": "lookup", "schema_path": parent + "/properties/private-key"},
            _context(tmp_path),
        )
    error = raised.value
    assert error.failure_code == "invalid_arguments" and error.retryable
    hint = error.recovery_hint or ""
    assert parent + ("/properties" if properties is not None else "") in hint
    assert "private-key" not in str(error) + hint
    assert ("additionalProperties" in hint) == (additional is not False)
    if isinstance(additional, dict):
        assert parent + "/additionalProperties" in hint
    if additional is True:
        assert "extra keys" in hint and "For entity selections" in hint
        assert "entity schema" in hint


def test_missing_path_bounds_advice_for_long_keys(tmp_path: Path) -> None:
    key = "a" * 501
    tool = CatalogTool("wide", input_schema={"properties": {key: {}}})
    reader = ToolDescribeTool(ToolCatalog((DiscoveryEntry(tool, "builtin"),)))
    with pytest.raises(ToolError) as raised:
        run_tool(
            reader,
            {"name": "wide", "schema_path": f"/input_schema/properties/{key}/bad"},
            _context(tmp_path),
        )
    hint = raised.value.recovery_hint
    assert hint and len(hint) <= 500 and "name alone" in hint


def test_absent_output_schema_distinguishes_null_from_missing_child(tmp_path: Path) -> None:
    reader = ToolDescribeTool(ToolCatalog((DiscoveryEntry(CatalogTool("lookup"), "mcp:db"),)))
    context = _context(tmp_path)
    args = {"name": "lookup", "schema_path": "/output_schema"}
    assert _payload(reader, args, context)["schema_value"] is None
    with pytest.raises(ToolError) as raised:
        run_tool(reader, {**args, "schema_path": "/output_schema/private-key"}, context)
    error = raised.value
    assert error.failure_code == "invalid_arguments" and error.retryable
    assert error.recovery_hint and "text" in error.recovery_hint
    assert "private-key" not in str(error) + error.recovery_hint


def test_realistic_mcp_tool_fits_inline_search_details(tmp_path: Path) -> None:
    """Typical ~2.5 KiB MCP schemas stay inline in tool_search without extra tool_describe."""
    tool = CatalogTool(
        "mcp__devhub__list_workflow_runs",
        description="List workflow runs for a repository.",
        input_schema={
            "type": "object",
            "properties": {
                "owner": {"type": "string", "description": "Repository owner." * 10},
                "repo": {"type": "string", "description": "Repository name." * 10},
                "branch": {"type": "string", "description": "Branch filter." * 10},
                "status": {"type": "string", "description": "Workflow status." * 10},
                "per_page": {"type": "integer", "description": "Page size." * 10},
            },
            "required": ["owner", "repo"],
        },
        output_schema={
            "type": "object",
            "properties": {
                "workflow_runs": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "integer"},
                            "status": {"type": "string"},
                            "conclusion": {"type": ["string", "null"]},
                            "head_sha": {"type": "string"},
                        },
                        "required": ["id", "status", "head_sha"],
                    },
                }
            },
            "required": ["workflow_runs"],
        },
    )
    search, describe = discovery_tools(ToolCatalog((DiscoveryEntry(tool, "mcp:devhub"),)))
    hit = _payload(search, {"query": "workflow runs"}, _context(tmp_path))["tools"][0]
    detail = _payload(describe, {"name": tool.name}, _context(tmp_path))
    assert hit["details"]["input_schema"] == detail["input_schema"]
    assert hit["details"]["output_schema"] == detail["output_schema"]
    assert hit["details"]["required_args"] == ["owner", "repo"]


def test_oversized_output_schema_still_exposes_argument_names(tmp_path: Path) -> None:
    """When output_schema alone exceeds the detail cap, search still returns arg names."""
    big_output = {
        "type": "object",
        "properties": {
            f"field_{i}": {"type": "string", "description": "x" * 100} for i in range(50)
        },
    }
    tool = CatalogTool(
        "mcp__devhub__huge_output",
        input_schema={
            "type": "object",
            "properties": {"owner": {"type": "string"}, "page": {"type": "integer"}},
            "required": ["owner"],
        },
        output_schema=big_output,
    )
    search = ToolSearchTool(ToolCatalog((DiscoveryEntry(tool, "mcp:devhub"),)))
    hit = _payload(search, {"query": "huge_output"}, _context(tmp_path))["tools"][0]
    assert "details" not in hit
    assert hit["required_args"] == ["owner"]
    assert hit["optional_args"] == ["page"]
    assert "script_receives" in hit


def test_unknown_tool_suggests_close_catalog_names(tmp_path: Path) -> None:
    catalog = ToolCatalog(
        (
            DiscoveryEntry(CatalogTool("mcp__devhub__get_issues"), "mcp:devhub"),
            DiscoveryEntry(CatalogTool("mcp__devhub__get_prs"), "mcp:devhub"),
            DiscoveryEntry(CatalogTool("mcp__devhub__get_branches"), "mcp:devhub"),
            DiscoveryEntry(CatalogTool("mcp__devhub__get_commits"), "mcp:devhub"),
            DiscoveryEntry(CatalogTool("mcp__devhub__list_reviews"), "mcp:devhub"),
            DiscoveryEntry(CatalogTool("read"), "builtin"),
        )
    )
    describe = ToolDescribeTool(catalog)
    with pytest.raises(ToolError) as exc:
        run_tool(describe, {"name": "mcp__devhub__get_comits"}, _context(tmp_path))
    assert exc.value.failure_code == "unknown_tool"
    assert exc.value.recovery_hint is not None
    assert "mcp__devhub__get_commits" in exc.value.recovery_hint

    with pytest.raises(ToolError) as exc_typo:
        run_tool(describe, {"name": "mcp__devhub__list_reviewz"}, _context(tmp_path))
    assert exc_typo.value.recovery_hint is not None
    assert "mcp__devhub__list_reviews" in exc_typo.value.recovery_hint


def test_huge_output_over_16kib_still_exposes_argument_names(tmp_path: Path) -> None:
    huge_output = {
        "type": "object",
        "properties": {
            f"field_{i}": {"type": "string", "description": "x" * 200} for i in range(100)
        },
    }
    tool = CatalogTool(
        "mcp__devhub__enormous_output",
        input_schema={
            "type": "object",
            "properties": {"owner": {"type": "string"}, "page": {"type": "integer"}},
            "required": ["owner"],
        },
        output_schema=huge_output,
    )
    search = ToolSearchTool(ToolCatalog((DiscoveryEntry(tool, "mcp:devhub"),)))
    hit = _payload(search, {"query": "enormous_output"}, _context(tmp_path))["tools"][0]
    assert "details" not in hit
    assert hit["required_args"] == ["owner"]
    assert hit["optional_args"] == ["page"]


def test_search_output_schema_matches_all_emitted_shapes(tmp_path: Path) -> None:
    """Every key emitted across search response variants matches ToolSearchTool.output_schema."""
    big_output = {
        "type": "object",
        "properties": {
            f"field_{i}": {"type": "string", "description": "x" * 100} for i in range(50)
        },
    }
    catalog = ToolCatalog(
        (
            DiscoveryEntry(
                CatalogTool(
                    "mcp__devhub__detailed",
                    description="Long summary " + "x" * 300,
                    output_schema={"type": "object", "properties": {"id": {"type": "integer"}}},
                ),
                "mcp:devhub",
            ),
            DiscoveryEntry(
                CatalogTool(
                    "mcp__devhub__huge",
                    input_schema={
                        "type": "object",
                        "properties": {"owner": {"type": "string"}, "page": {"type": "integer"}},
                        "required": ["owner"],
                    },
                    output_schema=big_output,
                ),
                "mcp:devhub",
            ),
            DiscoveryEntry(CatalogTool("read", description="Read a file."), "builtin"),
        )
    )
    search = ToolSearchTool(catalog)
    item_schema = search.output_schema["properties"]["tools"]["items"]
    assert isinstance(item_schema, dict)
    item_props = set(item_schema["properties"])
    item_required = set(item_schema["required"])
    details_schema = item_schema["properties"]["details"]
    details_props = set(details_schema["properties"])
    details_required = set(details_schema["required"])

    seen_item_keys: set[str] = set()
    for query in ("", "detailed", "huge", "read"):
        payload = _payload(search, {"query": query}, _context(tmp_path))
        for hit in payload["tools"]:
            assert item_required <= hit.keys() <= item_props
            seen_item_keys.update(hit.keys())
            if "details" in hit:
                assert details_required <= hit["details"].keys() <= details_props
    assert {
        "summary",
        "summary_omitted_chars",
        "details",
        "script_receives",
        "required_args",
        "optional_args",
    } <= seen_item_keys
