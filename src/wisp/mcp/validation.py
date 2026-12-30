"""Advisory, session-local feedback for MCP field and operator rejections."""

from __future__ import annotations

import re
from collections import deque
from collections.abc import Mapping

_NAME = r"[A-Za-z_][A-Za-z0-9_]{0,47}"
_OPERATOR = re.compile(rf"^\$\.({_NAME}): Unsupported operator (\${_NAME}) for ")
_SELECTION = re.compile(
    rf"^Invalid selection:\s*-\s*'({_NAME})' has no field '({_NAME})'\. Available fields: ([^\n]+)"
)
_FILTER = re.compile(rf"^Unsupported filter field \$\.({_NAME})\. Filterable fields:")
_PARENT_SELECTION = '{"select":{"id":true,"parentIssue":{"select":{"id":true}}}}'
_EQUALITY_GUIDE = "Use $is to match and $not to exclude."
_RECHECK = "Check all selected fields and filter operators against the entity schema."


def _open_filter(rule: Mapping[str, object]) -> bool:
    """Recognize a free-form filter map, including string-keyed MCP records."""
    if rule.keys() - {
        "type",
        "title",
        "description",
        "propertyNames",
        "additionalProperties",
    }:
        return False
    return (
        rule.get("type", "object") == "object"
        and rule.get("propertyNames", {}) in ({}, {"type": "string"})
        and (
            rule.get("additionalProperties", True) is True or rule.get("additionalProperties") == {}
        )
    )


def _open_selection(selection: object) -> bool:
    if not isinstance(selection, dict) or selection.get("type", "object") != "object":
        return False
    return selection.get("additionalProperties") is not False and not selection.keys() & {
        "properties",
        "oneOf",
        "anyOf",
        "allOf",
        "$ref",
        "patternProperties",
    }


def issue_examples(description: str, schema: Mapping[str, object]) -> str | None:
    """Give callers conditional examples before their first Issue schema read.

    Args:
        description (str): Description of the ListIssues tool.
        schema (Mapping[str, object]): Server-declared input schema.

    Returns:
        str | None: Fixed guidance for open inputs that reference entity discovery.
    """
    properties = schema.get("properties")
    if not isinstance(properties, dict) or "filter" not in properties:
        return None
    selection = properties.get("select")
    filters = properties["filter"]

    def references_reader(text: object) -> bool:
        return isinstance(text, str) and re.search(r"\bDescribeEntityTypes\b", text) is not None

    referenced = references_reader(description) or (
        isinstance(selection, dict) and references_reader(selection.get("description"))
    )
    # A selection can be a reference even when the filter is open.
    examples = []
    if (
        isinstance(filters, dict)
        and _open_filter(filters)
        and (referenced or references_reader(filters.get("description")))
    ):
        examples.append(
            "If Issue.statusType uses EqualValueOperators, check its allowed values. "
            f"{_EQUALITY_GUIDE} If completed is supported, exclude it with "
            '{"filter":{"statusType":{"$not":"completed"}}}.'
        )
    if referenced and _open_selection(selection):
        examples.append(f"If Issue declares parentIssue, select both IDs with {_PARENT_SELECTION}.")
    return " ".join(examples) or None


def validation_hint(message: str, arguments: Mapping[str, object]) -> str | None:
    """Recognize a server rejection only when the named key is in this request.

    Keep raw error text, values and unrestricted server suggestions out of
    recovery metadata. A match never authorizes a retry or changes arguments.
    """

    filters = arguments.get("filter")
    if isinstance(filters, Mapping):
        if hint := _filter_hint(message, filters):
            return hint
    selection = arguments.get("select")
    if isinstance(selection, Mapping) and (match := _SELECTION.match(message)):
        entity, field, available = match.groups()
        if field in selection:
            hint = f"Unsupported select.{field}."
            qualified = field + entity
            if qualified in (item.strip() for item in available.split(",")):
                hint += f" The server lists {qualified}."
            return f"{hint} {_RECHECK}"
    return None


def _filter_hint(message: str, filters: Mapping[str, object]) -> str | None:
    if match := _OPERATOR.match(message):
        field, operator = match.groups()
        expression = filters.get(field)
        if isinstance(expression, Mapping) and operator in expression:
            hint = f"Unsupported {operator} on filter.{field}."
            if "{ $is?: T; $not?: T }" in message:
                hint += f" The reported equality operators are $is and $not. {_EQUALITY_GUIDE}"
            return f"{hint} {_RECHECK}"
    if match := _FILTER.match(message):
        field = match[1]
        if field in filters:
            if field == "id":
                return "Find the server's retrieval tool for lookup by ID. Avoid filter.id."
            return f"filter.{field} is unsupported. {_RECHECK}"
    return None


def _issue_hint(result: object) -> str | None:
    """Recognize known schema fragments and retain only fixed guidance."""
    entities = result.get("entityTypes") if isinstance(result, dict) else None
    if not isinstance(entities, list) or len(entities) > 32:
        return None
    for entity in entities:
        if not isinstance(entity, dict) or entity.get("name") != "Issue":
            continue
        definition = entity.get("definition")
        if (
            not isinstance(definition, str)
            or len(definition) > 65536
            or not definition.startswith("type Issue = {")
        ):
            return None
        lines = definition.splitlines()
        hints = []
        if any(line.startswith('    parentIssue: Entity<Issue, "ref">;') for line in lines):
            hints.append(f"Use a nested select for select.parentIssue, e.g. {_PARENT_SELECTION}.")
        if "type EqualValueOperators<T> = { $is?: T; $not?: T };" in lines:
            filter_hints = []
            for field in ("status", "statusType"):
                alias = field[0].upper() + field[1:] + "BlockFilter"
                if any(
                    line.startswith(f"    {field}: ") and line.endswith(f"// Filter: {alias}")
                    for line in lines
                ) and any(
                    line.startswith(f"type {alias} = EqualValueOperators<") for line in lines
                ):
                    filter_hints.append(f"filter.{field} supports $is and $not.")
            if filter_hints:
                hints.extend([*filter_hints, _EQUALITY_GUIDE])
        return " ".join(hints) or None
    return None


class McpSchemaMemory:
    """Keep bounded schema hints for the active conversation and tool instance."""

    def __init__(self) -> None:
        self._notes: deque[tuple[object, str]] = deque(maxlen=32)
        self._issues: deque[tuple[object, str]] = deque(maxlen=16)

    def observe_entities(
        self, reader: object, arguments: Mapping[str, object], result: object
    ) -> None:
        """Refresh advisory Issue guidance on an explicit, successful schema read.

        Args:
            reader (object): Registered schema reader.
            arguments (Mapping[str, object]): Requested entity types.
            result (object): Untrusted structured response.
        """
        types = arguments.get("types")
        if not isinstance(types, list) or len(types) > 32 or "Issue" not in types:
            return
        for index, (tool, _) in enumerate(self._issues):
            if tool is reader:
                del self._issues[index]
                break
        if hint := _issue_hint(result):
            self._issues.append((reader, hint))

    def issue_hint(self, reader: object, target: object) -> str | None:
        """Return schema advice for a visible reader and its sibling list tool."""
        source = getattr(reader, "schema_source", None)
        if (
            source is None
            or source is not getattr(target, "schema_source", None)
            or getattr(target, "remote_name", None) != "ListIssues"
        ):
            return None
        return next((hint for tool, hint in self._issues if tool is reader), None)

    def remember(self, tool: object, hint: str) -> None:
        """Record a validated constraint, never the original request or response."""

        for index, (target, previous) in enumerate(self._notes):
            if target is tool and previous == hint:
                del self._notes[index]
                break
        self._notes.append((tool, hint))

    def for_tool(self, tool: object) -> tuple[str, ...]:
        """Return recent guidance only for this exact registered tool."""

        return tuple(hint for target, hint in reversed(self._notes) if target is tool)[:3]
