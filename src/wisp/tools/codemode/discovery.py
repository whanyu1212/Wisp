"""Bounded discovery of the exact tools available to one codemode run.

The caller supplies the filtered catalog. Discovery never grants permission or
executes catalog tools; it only reports their schemas and invocation contracts.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Literal

from wisp.tool_types import ToolSafety
from wisp.tools.base import Tool, ToolArguments, ToolInputSchema
from wisp.tools.codemode.calls import CODEMODE
from wisp.tools.codemode.guidance import SCRIPT_GUIDE
from wisp.tools.codemode.result_types import ScriptReturn, script_return
from wisp.tools.context import ToolContext
from wisp.tools.discovery import ToolQuery, schema_guidance, tool_summary, unknown_tool_hint
from wisp.tools.result import ToolArgumentError, ToolError, ToolResult

TOOL_SEARCH = "tool_search"
TOOL_DESCRIBE = "tool_describe"
DISCOVERY_TOOL_NAMES = (TOOL_SEARCH, TOOL_DESCRIBE)
DEFAULT_SEARCH_RESULTS = 8
MAX_SEARCH_RESULTS = 20
MAX_DISCOVERY_BYTES = 16_384
_MAX_SUMMARY_CHARS = 240
_MAX_DETAILED_MATCHES = 3
_MAX_MATCH_DETAIL_BYTES = 4096
_MAX_PREVIEW_HINT_BYTES = 1024
_MAX_ARG_NAMES_BYTES = 1024
_MAX_SUGGESTIONS = 3


@dataclass(frozen=True, slots=True)
class DiscoveryEntry:
    """A callable tool and the run-specific metadata its owner already resolved."""

    tool: Tool
    namespace: str
    guidelines: tuple[str, ...] = ()
    requires_confirmation: bool = False
    connected: bool = True
    invocation: Literal["function", "mcp_call"] = "function"

    @property
    def name(self) -> str:
        return self.tool.name


@dataclass(frozen=True, slots=True)
class ToolCatalog:
    """The permitted tools for a run, preserving registration order on ties.

    Duplicate callable names are rejected: a namespace is metadata, not an
    alternate way to address an ambiguous script function.
    """

    entries: tuple[DiscoveryEntry, ...] = ()
    _by_name: dict[str, DiscoveryEntry] = field(init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        by_name: dict[str, DiscoveryEntry] = {}
        for entry in self.entries:
            if entry.name in by_name:
                raise ValueError(f"Duplicate discovery tool name: {entry.name}")
            by_name[entry.name] = entry
        object.__setattr__(self, "_by_name", by_name)

    def get(self, name: str) -> DiscoveryEntry | None:
        return self._by_name.get(name)

    def search(self, query: str) -> tuple[DiscoveryEntry, ...]:
        """Rank name, namespace, and description matches; an empty query lists all."""

        if not query.strip():
            return self.entries
        ranking = ToolQuery(query)
        scored: list[tuple[int, int, DiscoveryEntry]] = []
        for position, entry in enumerate(self.entries):
            score = ranking.score(entry.tool, entry.namespace, entry.tool.description)
            if score:
                scored.append((-score, position, entry))
        return tuple(entry for _score, _position, entry in sorted(scored))


def _metadata(entry: DiscoveryEntry) -> dict[str, object]:
    return {
        "name": entry.name,
        "callable_name": entry.name if entry.invocation == "function" else "mcp_call",
        "invocation": entry.invocation,
        "namespace": entry.namespace,
        "safety": entry.tool.safety,
        "requires_confirmation": entry.requires_confirmation,
        "connected": entry.connected,
    }


def _json(value: object, *, allow_nan: bool = True) -> str:
    # JSON permits these Unicode line separators literally, but the surrounding
    # tool-output line budget counts them as line breaks.
    return (
        json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=allow_nan)
        .replace("\u0085", "\\u0085")
        .replace("\u2028", "\\u2028")
        .replace("\u2029", "\\u2029")
    )


def _size(value: object) -> int:
    return len(_json(value).encode("utf-8"))


def _budget(context: ToolContext) -> int:
    if context.max_output_lines < 1:
        raise ToolError("Discovery needs at least one output line", failure_code="invalid_result")
    return min(MAX_DISCOVERY_BYTES, max(0, context.max_output_bytes))


def _result(payload: dict[str, object], budget: int, *, truncated: bool = False) -> ToolResult:
    text = _json(payload)
    if len(text.encode("utf-8")) > budget:
        raise ToolError(
            "Discovery output budget is too small for a complete JSON response; "
            "increase max_output_bytes",
            failure_code="invalid_result",
        )
    return ToolResult(text=text, structured=payload, truncated=truncated)


def _arguments(arguments: ToolArguments, allowed: set[str]) -> None:
    if arguments.keys() - allowed:
        raise ToolArgumentError("Discovery received unknown argument fields")


def _integer(arguments: ToolArguments, name: str, default: int, *, minimum: int) -> int:
    value = arguments.get(name, default)
    if type(value) is not int or value < minimum or (name == "limit" and value > 20):
        suffix = " through 20" if name == "limit" else " or greater"
        raise ToolArgumentError(f"Discovery {name} must be an integer from {minimum}{suffix}")
    return value


def _schemas(entry: DiscoveryEntry) -> dict[str, object]:
    declared_output: object = getattr(entry.tool, "output_schema", None)
    output_schema = dict(declared_output) if isinstance(declared_output, Mapping) else None
    return {
        "input_schema": dict(entry.tool.input_schema),
        "output_schema": output_schema,
    }


_CONDITIONAL_INPUTS = frozenset(
    {
        "$ref",
        "$dynamicRef",
        "oneOf",
        "anyOf",
        "allOf",
        "not",
        "if",
        "dependentRequired",
        "dependencies",
        "dependentSchemas",
    }
)


def _argument_names(schema: ToolInputSchema) -> tuple[list[str] | None, list[str] | None]:
    """Summarize declared top-level parameters without rewriting the schema.

    Args:
        schema (ToolInputSchema): Original tool input schema.

    Returns:
        tuple[list[str] | None, list[str] | None]: Required and optional names in
        declaration order. Unknown, conditional or oversized lists use null.
    """
    if schema.get("type") != "object" or _CONDITIONAL_INPUTS.intersection(schema):
        return None, None
    required = schema.get("required", [])
    properties = schema.get("properties", {})
    if not isinstance(required, list) or not all(isinstance(key, str) for key in required):
        return None, None
    if not isinstance(properties, Mapping) or not all(isinstance(key, str) for key in properties):
        return None, None
    names = set(required)
    optional = [name for name in properties if name not in names]
    return (
        required if _size(required) <= _MAX_ARG_NAMES_BYTES else None,
        optional if _size(optional) <= _MAX_ARG_NAMES_BYTES else None,
    )


def _return_contract(entry: DiscoveryEntry, output: object) -> ScriptReturn:
    return script_return(
        entry.name,
        output if isinstance(output, dict) else None,
        via_mcp_call=entry.invocation == "mcp_call",
    )


def _details(
    entry: DiscoveryEntry,
    catalog: ToolCatalog,
    context: ToolContext,
    schemas: dict[str, object],
    returns: ScriptReturn,
) -> dict[str, object]:
    """Share the same input, return and usage guidance between both readers."""
    required, optional = _argument_names(entry.tool.input_schema)
    return dict(
        required_args=required,
        optional_args=optional,
        script_receives=returns.hint,
        result_type=returns.kind,
        description=entry.tool.description,
        guidelines=[
            *schema_guidance(entry.tool, catalog.entries, context.mcp_schema_memory),
            *context.mcp_schema_memory.for_tool(entry.tool),
            *entry.guidelines,
        ],
        **schemas,
    )


def _add_details(
    page: tuple[DiscoveryEntry, ...],
    catalog: ToolCatalog,
    context: ToolContext,
    summaries: list[dict[str, object]],
    payload: dict[str, object],
    budget: int,
) -> None:
    """Spend only space left after pagination, never displacing a search result."""
    for entry, record in zip(page[:_MAX_DETAILED_MATCHES], summaries, strict=False):
        try:
            schemas = _schemas(entry)
            output = schemas["output_schema"]
            output_size = _size(output) if isinstance(output, dict) else 0
            full = _size(schemas) <= _MAX_MATCH_DETAIL_BYTES
            if full or (isinstance(output, dict) and output_size <= MAX_DISCOVERY_BYTES):
                returns = _return_contract(entry, output)
                # Drop optional row keys before sacrificing the input or output schema.
                if full:
                    details = _details(entry, catalog, context, schemas, returns)
                    if _add_preview(record, "details", details, payload, budget):
                        continue
                    if returns.compact:
                        details["script_receives"] = returns.compact
                        if _add_preview(record, "details", details, payload, budget):
                            continue
                if isinstance(output, dict):
                    for hint in (returns.hint, returns.compact):
                        if hint and _add_preview(
                            record,
                            "script_receives",
                            hint,
                            payload,
                            budget,
                            max_bytes=_MAX_PREVIEW_HINT_BYTES,
                        ):
                            break
            if output_size > _MAX_MATCH_DETAIL_BYTES:
                required, optional = _argument_names(entry.tool.input_schema)
                if required is not None and optional is not None:
                    if _add_preview(
                        record,
                        "required_args",
                        required,
                        payload,
                        budget,
                        max_bytes=_MAX_ARG_NAMES_BYTES,
                    ) and not _add_preview(
                        record,
                        "optional_args",
                        optional,
                        payload,
                        budget,
                        max_bytes=_MAX_ARG_NAMES_BYTES,
                    ):
                        del record["required_args"]
        except (TypeError, ValueError, RecursionError):
            # An extension may supply a nested Mapping that JSON cannot encode.
            # A failed optional preview must not cost the page its summaries.
            continue


def _add_preview(
    record: dict[str, object],
    key: str,
    value: object,
    payload: dict[str, object],
    budget: int,
    *,
    max_bytes: int = _MAX_MATCH_DETAIL_BYTES,
) -> bool:
    """Add optional search guidance only if both the match and the page fit.

    Args:
        record (dict[str, object]): Match included in the response.
        key (str): Optional field name.
        value (object): Full details or a compact result hint.
        payload (dict[str, object]): Already paginated search response.
        budget (int): Maximum UTF-8 bytes in the response.
        max_bytes (int): Maximum serialized size for ``value`` alone.

    Returns:
        bool: Whether the field fit without displacing a match.
    """
    if len(_json(value, allow_nan=False).encode("utf-8")) > max_bytes:
        return False
    record[key] = value
    if _size(payload) > budget:
        del record[key]
        return False
    return True


class ToolSearchTool:
    """Find callable tools with optional details for small keyword matches."""

    name = TOOL_SEARCH
    description = (
        "Search all tools callable from codemode by name, namespace or description. "
        "An empty query lists summaries. A keyword search can include details with complete "
        "schemas, script_receives and guidelines. Large matches can show script_receives "
        "alone. Reuse details directly. Use tool_describe "
        "for missing details. Copy the exact name to describe a match. Use callable_name "
        "and invocation to call it."
    )
    safety: ToolSafety = "read"
    input_schema: ToolInputSchema = {
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": (
                    "Search keywords matched against tool name, namespace, and description; "
                    "empty string lists all."
                ),
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": 20,
                "default": 8,
                "description": "Maximum number of tool summaries to return (1 through 20).",
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "default": 0,
                "description": "0-based result offset for pagination.",
            },
        },
        "required": ["query"],
        "additionalProperties": False,
    }
    output_schema: ToolInputSchema = {
        "type": "object",
        "properties": {
            "tools": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "callable_name": {"type": "string"},
                        "invocation": {"type": "string"},
                        "namespace": {"type": "string"},
                        "safety": {"type": "string"},
                        "requires_confirmation": {"type": "boolean"},
                        "connected": {"type": "boolean"},
                        "summary": {"type": "string"},
                        "guidelines": {"type": "array", "items": {"type": "string"}},
                        "summary_omitted_chars": {"type": "integer"},
                        "details": {
                            "type": "object",
                            "properties": {
                                "required_args": {
                                    "type": ["array", "null"],
                                    "items": {"type": "string"},
                                },
                                "optional_args": {
                                    "type": ["array", "null"],
                                    "items": {"type": "string"},
                                },
                                "script_receives": {"type": "string"},
                                "result_type": {"type": "string"},
                                "description": {"type": "string"},
                                "guidelines": {"type": "array", "items": {"type": "string"}},
                                "input_schema": {
                                    "type": "object",
                                    "additionalProperties": True,
                                },
                                "output_schema": {
                                    "type": ["object", "null"],
                                    "additionalProperties": True,
                                },
                            },
                            "required": [
                                "required_args",
                                "optional_args",
                                "script_receives",
                                "result_type",
                                "description",
                                "guidelines",
                                "input_schema",
                                "output_schema",
                            ],
                            "additionalProperties": False,
                        },
                        "script_receives": {"type": "string"},
                        "required_args": {"type": "array", "items": {"type": "string"}},
                        "optional_args": {"type": "array", "items": {"type": "string"}},
                    },
                    "required": [
                        "name",
                        "callable_name",
                        "invocation",
                        "namespace",
                        "safety",
                        "requires_confirmation",
                        "connected",
                    ],
                    "additionalProperties": False,
                },
            },
            "total_matches": {"type": "integer"},
            "next_offset": {"type": ["integer", "null"]},
        },
        "required": ["tools", "total_matches", "next_offset"],
    }

    def __init__(self, catalog: ToolCatalog) -> None:
        self._catalog = catalog

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        _arguments(arguments, {"query", "limit", "offset"})
        query = arguments.get("query")
        if not isinstance(query, str):
            raise ToolArgumentError("tool_search.query must be a string")
        limit = _integer(arguments, "limit", DEFAULT_SEARCH_RESULTS, minimum=1)
        offset = _integer(arguments, "offset", 0, minimum=0)
        budget = _budget(context)
        matches = self._catalog.search(query)
        summaries: list[dict[str, object]] = []
        payload: dict[str, object] = {
            "tools": summaries,
            "total_matches": len(matches),
            "next_offset": None,
        }
        page = matches[offset : offset + limit]
        for entry in page:
            summary = tool_summary(entry.tool.description)
            record = _metadata(entry)
            record["summary"] = summary[:_MAX_SUMMARY_CHARS]
            if guidance := schema_guidance(entry.tool, self._catalog.entries):
                record["guidelines"] = list(guidance)
            if len(summary) > _MAX_SUMMARY_CHARS:
                record["summary_omitted_chars"] = len(summary) - _MAX_SUMMARY_CHARS
            summaries.append(record)
            next_offset = offset + len(summaries)
            payload["next_offset"] = next_offset if next_offset < len(matches) else None
            if "guidelines" in record and _size(payload) > budget:
                record.pop("guidelines")
            if _size(payload) > budget:
                record.pop("summary", None)
                record["summary_omitted_chars"] = len(summary)
            if _size(payload) > budget:
                summaries.pop()
                break
        next_offset = offset + len(summaries)
        payload["next_offset"] = next_offset if next_offset < len(matches) else None
        if not summaries and offset < len(matches):
            raise ToolError(
                "Discovery output budget is too small for one tool summary; "
                "increase max_output_bytes",
                failure_code="invalid_result",
            )
        if query.strip():
            _add_details(page, self._catalog, context, summaries, payload, budget)
        return _result(payload, budget, truncated=payload["next_offset"] is not None)


class ToolDescribeTool:
    """Describe one exact callable name, with bounded, navigable schema results."""

    name = TOOL_DESCRIBE
    description = (
        "Describe one exact tool name: inputs, output schema, script return semantics, "
        "guidelines and permissions. Start with name alone. Use required_args and optional_args "
        "for declared names. [] means none, null means inspect input_schema. "
        "A null output_schema means text "
        "with no schema children. For omitted schemas use the omitted_fields entry's "
        "schema_path, a JSON Pointer rooted at /input_schema or "
        "/output_schema. Oversized subtrees return paged child paths; follow a path "
        "or next_offset with offset. A returned schema_value is always complete. "
        "Follow invocation and script_receives for the calling convention and result."
    )
    safety: ToolSafety = "read"
    input_schema: ToolInputSchema = {
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "Exact callable tool name to describe.",
            },
            "schema_path": {
                "type": "string",
                "description": (
                    "Optional JSON Pointer rooted at /input_schema or /output_schema to inspect "
                    "a large schema subtree."
                ),
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "default": 0,
                "description": "0-based child-path offset when paging an oversized schema subtree.",
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": 20,
                "default": 8,
                "description": "Maximum number of child paths to return per page (1 through 20).",
            },
        },
        "required": ["name"],
        "additionalProperties": False,
    }
    # An open result covers a tool description, a schema page or the script guide.
    output_schema: ToolInputSchema = {"type": "object", "additionalProperties": True}

    def __init__(self, catalog: ToolCatalog) -> None:
        self._catalog = catalog

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        _arguments(arguments, {"name", "schema_path", "offset", "limit"})
        name = arguments.get("name")
        if not isinstance(name, str):
            raise ToolArgumentError("tool_describe.name must be a string")
        entry = self._catalog.get(name)
        if name == CODEMODE and entry is None:
            if len(arguments) != 1:
                raise ToolArgumentError(
                    "For the script guide use tool_describe(name='codemode') alone"
                )
            return _result({"name": CODEMODE, "guide": SCRIPT_GUIDE}, _budget(context))
        if entry is None:
            raise ToolError(
                "No tool with that exact name is available in this run",
                failure_code="unknown_tool",
                retryable=True,
                recovery_hint=_unknown_tool_hint(self._catalog, name),
            )
        offset = _integer(arguments, "offset", 0, minimum=0)
        limit = _integer(arguments, "limit", DEFAULT_SEARCH_RESULTS, minimum=1)
        budget = _budget(context)
        schemas = _schemas(entry)
        if "schema_path" in arguments:
            path = arguments["schema_path"]
            if not isinstance(path, str):
                raise ToolArgumentError("tool_describe.schema_path must be a JSON Pointer string")
            return _schema_result(schemas, path, offset=offset, limit=limit, budget=budget)
        if "offset" in arguments or "limit" in arguments:
            raise ToolArgumentError("Describe offset and limit require schema_path")
        payload = _metadata(entry)
        returns = _return_contract(entry, schemas["output_schema"])
        payload.update(_details(entry, self._catalog, context, schemas, returns))
        omitted: dict[str, object] = {}
        payload["omitted_fields"] = omitted
        if returns.compact and _size(payload) > budget:
            payload["script_receives"] = returns.compact
        for field_name in (
            "input_schema",
            "optional_args",
            "required_args",
            "output_schema",
            "description",
            "guidelines",
            "script_receives",
        ):
            if _size(payload) <= budget:
                break
            size = _size(payload[field_name])
            marker: dict[str, object] = {"size_bytes": size}
            if field_name.endswith("_schema"):
                marker["schema_path"] = f"/{field_name}"
            # A marker can cost more than an empty list or a null schema.
            if _size(marker) < size:
                del payload[field_name]
                omitted[field_name] = marker
        return _result(payload, budget, truncated=bool(omitted))


def _unknown_tool_hint(catalog: ToolCatalog, name: str) -> str:
    """Suggest close permitted catalog names when ``tool_describe`` misses."""

    return unknown_tool_hint(
        name,
        [entry.name for entry in catalog.entries],
        [entry.name for entry in catalog.search(name)[:_MAX_SUGGESTIONS]],
        fallback="Find the callable name with tool_search.",
        limit=_MAX_SUGGESTIONS,
    )


def _missing_path(prefix: str, node: object, *, in_properties: bool) -> ToolError:
    """Explain the nearest existing schema node without echoing a guessed child.

    Args:
        prefix (str): Resolved JSON Pointer, with the original escapes.
        node (object): Closest containing schema.
        in_properties (bool): Whether the prefix points at its property list.

    Returns:
        ToolError: Retry guidance bounded for the tool result and nested call.
    """
    additional = node.get("additionalProperties") if isinstance(node, dict) else None
    hint = f"Inspect the nearest valid schema_path {_json(prefix)}."
    if additional is True:
        hint += (
            " additionalProperties=true leaves extra keys unspecified. "
            "For entity selections, check the entity schema for supported fields."
        )
    elif isinstance(additional, dict):
        base = prefix.removesuffix("/properties") if in_properties else prefix
        child = base + "/additionalProperties"
        hint += f" Inspect map values at {_json(child)}."
    if not prefix or len(hint) > 500:
        hint = "Use tool_describe with name alone and follow returned schema paths."
    return ToolError(
        f"schema_path does not exist. {hint}",
        failure_code="invalid_arguments",
        retryable=True,
        recovery_hint=hint,
    )


def _pointer(schemas: dict[str, object], path: str) -> object:
    """Resolve an RFC 6901 pointer without accepting ambiguous array indexes."""

    if path.startswith("/output_schema/") and schemas["output_schema"] is None:
        raise ToolError(
            "This tool has no output schema to navigate.",
            failure_code="invalid_arguments",
            retryable=True,
            recovery_hint="Use tool_describe with name alone. The script receives text.",
        )
    if not path.startswith(("/input_schema", "/output_schema")):
        raise ToolArgumentError("schema_path must start with /input_schema or /output_schema")
    value: object = schemas
    tokens = path[1:].split("/")
    parent: object = None
    in_properties = False
    for position, token in enumerate(tokens):
        if re.search(r"~(?![01])", token):
            raise ToolArgumentError("schema_path has an invalid JSON Pointer escape")
        key = token.replace("~1", "/").replace("~0", "~")
        if isinstance(value, dict) and key in value:
            in_properties = key == "properties" and not in_properties
            parent, value = value, value[key]
        elif (
            isinstance(value, list)
            and re.fullmatch(r"0|[1-9][0-9]*", key)
            and len(key) <= len(str(len(value)))
            and int(key) < len(value)
        ):
            in_properties = False
            parent, value = value, value[int(key)]
        else:
            prefix = "/".join(["", *tokens[:position]])
            raise _missing_path(
                prefix, parent if in_properties else value, in_properties=in_properties
            )
    return value


def _schema_result(
    schemas: dict[str, object], path: str, *, offset: int, limit: int, budget: int
) -> ToolResult:
    value = _pointer(schemas, path)
    complete: dict[str, object] = {"schema_path": path, "schema_value": value}
    if offset == 0 and _size(complete) <= budget:
        return _result(complete, budget)
    children: list[tuple[str, object]]
    if isinstance(value, dict):
        children = list(value.items())
        kind = "object"
    elif isinstance(value, list):
        children = [(str(index), child) for index, child in enumerate(value)]
        kind = "array"
    else:
        return _result(
            {"schema_path": path, "omitted": True, "size_bytes": _size(value)},
            budget,
            truncated=True,
        )
    items: list[dict[str, object]] = []
    payload: dict[str, object] = {
        "schema_path": path,
        "schema_kind": kind,
        "schema_items": items,
        "total_items": len(children),
        "next_offset": None,
    }
    for key, child in children[offset : offset + limit]:
        child_path = path + "/" + key.replace("~", "~0").replace("/", "~1")
        item: dict[str, object] = {"path": child_path, "value": child}
        items.append(item)
        payload["next_offset"] = offset + len(items)
        if _size(payload) > budget:
            item.pop("value")
            item.update(omitted=True, size_bytes=_size(child))
        if _size(payload) > budget:
            items.pop()
            break
    next_offset = offset + len(items)
    payload["next_offset"] = next_offset if next_offset < len(children) else None
    if not items and offset < len(children):
        raise ToolError(
            "Discovery output budget is too small for a schema child path; "
            "increase max_output_bytes",
            failure_code="invalid_result",
        )
    return _result(payload, budget, truncated=True)


def discovery_tools(catalog: ToolCatalog) -> tuple[Tool, ...]:
    """Return the two read-only discovery tools bound to this run's catalog."""

    return (ToolSearchTool(catalog), ToolDescribeTool(catalog))
