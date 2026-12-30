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
    if match := _SELECTION.match(message):
        entity, field, available = match.groups()
        return _selection_hint(arguments, entity, field, available)
    return None


def _selection_hint(
    arguments: Mapping[str, object], entity: str, field: str, available: str
) -> str | None:
    """Only diagnose a field actually requested for the rejected entity.

    Args:
        arguments (Mapping[str, object]): Original selection arguments.
        entity (str): Entity named in the rejection.
        field (str): Rejected field on that entity.
        available (str): Comma-separated fields listed by the server.

    Returns:
        str | None: Selection advice or None if the request does not match the rejection.
    """
    selection = arguments.get("select")
    path = "select"
    if "selectByType" in arguments:
        by_type = arguments["selectByType"]
        if not isinstance(by_type, Mapping):
            return None
        selection = by_type.get(entity)
        path = f"selectByType.{entity}"
    if not isinstance(selection, Mapping) or field not in selection:
        return None
    hint = f"Unsupported {path}.{field}."
    candidate = "issueStates" if (entity, field) == ("Team", "states") else field + entity
    if candidate in (item.strip() for item in available.split(",")):
        hint += f" The server lists {candidate}."
    return f"{hint} {_RECHECK}"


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


def _entity_hint(result: object, name: str) -> str | None:
    """Retain only fixed guidance from recognized declarations.

    Args:
        result (object): Untrusted structured response from the schema reader.
        name (str): Requested entity type.

    Returns:
        str | None: Advice for that type or None without a matching declaration.
    """
    entities = result.get("entityTypes") if isinstance(result, dict) else None
    if not isinstance(entities, list) or len(entities) > 32:
        return None
    for entity in entities:
        if not isinstance(entity, dict) or entity.get("name") != name:
            continue
        definition = entity.get("definition")
        if (
            not isinstance(definition, str)
            or len(definition) > 65536
            or not definition.startswith(f"type {name} = {{")
        ):
            return None
        lines = definition.splitlines()
        if name == "Issue":
            return _issue_hint(lines)
        if name == "Team":
            return _team_hint(lines)
    return None


def _team_hint(lines: list[str]) -> str | None:
    # Definitions can append other types with similarly named fields.
    try:
        end = lines.index("};")
        start = lines.index("  properties: {", 1, end) + 1
        stop = lines.index("  };", start, end)
    except ValueError:
        return None
    if '    issueStates: EntityList<WorkflowState, "list">;' in lines[start:stop]:
        return "Use selectByType.Team.issueStates for the team's workflow states."
    return None


def _issue_hint(lines: list[str]) -> str | None:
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
            ) and any(line.startswith(f"type {alias} = EqualValueOperators<") for line in lines):
                filter_hints.append(f"filter.{field} supports $is and $not.")
        if filter_hints:
            hints.extend([*filter_hints, _EQUALITY_GUIDE])
    return " ".join(hints) or None


class McpSchemaMemory:
    """Keep bounded schema hints for the active conversation and tool instance."""

    def __init__(self) -> None:
        self._notes: deque[tuple[object, str]] = deque(maxlen=32)
        self._entities: deque[tuple[object, str, str]] = deque(maxlen=32)

    def observe_entities(
        self, reader: object, arguments: Mapping[str, object], result: object
    ) -> None:
        """Refresh advisory entity guidance on an explicit, successful schema read.

        Args:
            reader (object): Registered schema reader.
            arguments (Mapping[str, object]): Requested entity types.
            result (object): Untrusted structured response.
        """
        types = arguments.get("types")
        if not isinstance(types, list) or len(types) > 32:
            return
        for name in ("Issue", "Team"):
            if name not in types:
                continue
            for index, (tool, entity, _) in enumerate(self._entities):
                if tool is reader and entity == name:
                    del self._entities[index]
                    break
            if hint := _entity_hint(result, name):
                self._entities.append((reader, name, hint))

    def entity_hint(self, reader: object, target: object) -> str | None:
        """Return only advice applicable to this reader's visible sibling.

        Args:
            reader (object): Visible schema reader that supplied the declaration.
            target (object): Tool being described.

        Returns:
            str | None: Advice for a supported tool on the same connection, if available.
        """
        source = getattr(reader, "schema_source", None)
        if source is None or source is not getattr(target, "schema_source", None):
            return None
        remote = getattr(target, "remote_name", None)
        if remote == "ListIssues":
            name = "Issue"
        elif remote == "RetrieveEntities":
            schema = getattr(target, "input_schema", None)
            props = schema.get("properties") if isinstance(schema, Mapping) else None
            if not isinstance(props, Mapping) or "selectByType" not in props:
                return None
            name = "Team"
        else:
            return None
        return next(
            (hint for tool, entity, hint in self._entities if tool is reader and entity == name),
            None,
        )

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
