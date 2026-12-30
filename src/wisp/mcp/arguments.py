"""Conservative structural preflight for remote tool calls."""

from __future__ import annotations

import re
from collections.abc import Mapping

_FIELD = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,47}")
_COMPLEX = frozenset(
    ("$ref", "$dynamicRef", "$recursiveRef", "anyOf", "oneOf", "allOf", "if", "not", "nullable")
)


def _field(path: str, name: str) -> str:
    return f"{path}.{name}" if _FIELD.fullmatch(name) else f"{path}[*]"


def check_structure(schema: Mapping[str, object], arguments: Mapping[str, object]) -> str | None:
    """Catch obvious mistakes without running server regexes or resolving references.

    Args:
        schema (Mapping[str, object]): Validated MCP input schema.
        arguments (Mapping[str, object]): Proposed call, never modified or echoed.

    Returns:
        str | None: First structural mismatch, or None to defer to the server.
    """
    return _Preflight().visit(schema, arguments, "arguments", 0)


class _Preflight:
    """Share a work budget across sibling fields, required keys and array items."""

    def __init__(self) -> None:
        self.remaining = 256

    def visit(self, rule: Mapping[str, object], value: object, path: str, depth: int) -> str | None:
        self.remaining -= 1
        if depth > 10 or not _COMPLEX.isdisjoint(rule):
            return None
        kind = rule.get("type")
        if kind == "object" and not isinstance(value, Mapping):
            return f"{path} must be an object"
        if kind == "array" and not isinstance(value, list):
            return f"{path} must be an array"
        if isinstance(value, Mapping):
            return self._object(rule, value, path, depth)
        items = rule.get("items")
        if isinstance(value, list) and isinstance(items, dict) and "prefixItems" not in rule:
            for index, item in enumerate(value):
                if not self.remaining:
                    break
                if error := self.visit(items, item, f"{path}[{index}]", depth + 1):
                    return error
        return None

    def _object(
        self, rule: Mapping[str, object], value: Mapping[str, object], path: str, depth: int
    ) -> str | None:
        required = rule.get("required")
        if isinstance(required, list):
            for key in required:
                if not self.remaining:
                    return None
                self.remaining -= 1
                if isinstance(key, str) and key not in value:
                    if depth == 0 and _FIELD.fullmatch(key):
                        return f"This call needs {key}"
                    return f"{_field(path, key)} is required"
        properties = rule.get("properties", {})
        if not isinstance(properties, dict):
            return None
        extra = rule.get("additionalProperties") if "patternProperties" not in rule else None
        for name, child in value.items():
            if not self.remaining:
                break
            if name in properties:
                sub, field = properties[name], _field(path, name)
            elif extra is False:
                return f"{path} contains an undeclared field; check the allowed properties"
            else:
                sub, field = extra, f"{path}[*]"
            if isinstance(sub, dict):
                if error := self.visit(sub, child, field, depth + 1):
                    return error
            else:
                self.remaining -= 1
        return None
