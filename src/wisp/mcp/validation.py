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
_RECHECK = "Check all selected fields and filter operators against the entity schema."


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
                hint += " The reported equality operators are $is and $not."
            return f"{hint} {_RECHECK}"
    if match := _FILTER.match(message):
        field = match[1]
        if field in filters:
            if field == "id":
                return "Find the server's retrieval tool for lookup by ID. Avoid filter.id."
            return f"filter.{field} is unsupported. {_RECHECK}"
    return None


class McpSchemaMemory:
    """Keep bounded schema hints for the active conversation and tool instance."""

    def __init__(self) -> None:
        self._notes: deque[tuple[object, str]] = deque(maxlen=32)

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
