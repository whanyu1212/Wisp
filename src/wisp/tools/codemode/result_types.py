"""Declare what an MCP tool with an output schema returns to a codemode script.

A script calls each tool as an async function. A tool that declares an output
schema returns its structured result, typed in the stubs the script is checked
against, so a field the schema lacks fails before the script runs. Every other
tool returns its text. Schemas come from MCP servers, so nothing in one is put
into the stubs unquoted, and large or odd schemas fall back to `Any`.
"""

from __future__ import annotations

from collections.abc import Mapping, Set
from dataclasses import dataclass
from typing import Literal

from typing_extensions import TypeAliasType

# The imports every stub file starts with, for the declarations below.
STUB_IMPORTS = "from typing import Any, NotRequired, TypedDict\n"

# How deep a schema is followed, and how many dicts one tool may declare, before
# the rest is typed `Any`. They keep a hostile schema from bloating the stubs.
_MAX_DEPTH = 6
_MAX_DICTS = 32
# The most top-level fields the codemode description names for one tool, and the
# longest name it shows: names come from the server, unbounded.
_MAX_LISTED_FIELDS = 12
_MAX_LISTED_FIELD_CHARS = 40

_SCALARS: dict[str, str] = {
    "string": "str",
    "integer": "int",
    "number": "float",
    "boolean": "bool",
    "null": "None",
}

ResultKind = TypeAliasType("ResultKind", Literal["dict", "unwrapped"])


@dataclass(frozen=True, slots=True)
class ResultType:
    """What a tool's structured result is, as a script receives it.

    Attributes:
        kind (ResultKind): ``dict`` returns the structured result itself;
            ``unwrapped`` returns its `result` field, for a schema that only wraps
            one value, as the MCP Python SDK does for a tool returning a list.
        annotation (str): The return type the stub declares.
        declarations (tuple[str, ...]): The `TypedDict` declarations it needs.
        summary (str): A short description for the codemode tool's description.
        preview (str): Optional Python example for a list or required list field.
        item_keys (tuple[str, ...]): Some required keys of objects in that list.
    """

    kind: ResultKind
    annotation: str
    declarations: tuple[str, ...]
    summary: str
    preview: str = ""
    item_keys: tuple[str, ...] = ()


def result_type(
    tool_name: str, schema: Mapping[str, object] | None, *, taken: Set[str]
) -> ResultType | None:
    """Return how ``tool_name``'s structured result is typed, or None to return text.

    A tool returns text when it declares no output schema, or one that only wraps a
    string in a `result` field: the MCP Python SDK gives every tool returning a
    string that schema, and its text is the same string.

    Args:
        tool_name (str): The tool's name as a script calls it.
        schema (Mapping[str, object] | None): Its output schema, already copied and
            checked to be a valid JSON Schema object.
        taken (Set[str]): Names the stubs already use, which a declaration must
            not reuse.

    Returns:
        ResultType | None: The return type and its declarations, or None.
    """

    if schema is None:
        return None
    builder = _Builder(f"{tool_name}_result", taken)
    wrapped = _wrapped_value(schema)
    if wrapped is not None:
        if wrapped.get("type") == "string":
            return None
        annotation = builder.annotation(wrapped, depth=0)
        array = wrapped.get("type") == "array" and "$ref" not in wrapped and "$ref" not in schema
        return ResultType(
            kind="unwrapped",
            annotation=annotation,
            declarations=tuple(builder.declarations),
            summary=_short(annotation),
            preview="data[:3]" if array else "",
            item_keys=_item_keys(schema, wrapped) if array else (),
        )
    annotation = builder.annotation({**schema, "type": "object"}, depth=0)
    fields = [
        name
        for name in _properties(schema)
        if isinstance(name, str) and name.isprintable() and len(name) <= _MAX_LISTED_FIELD_CHARS
    ]
    listed = ", ".join(fields[:_MAX_LISTED_FIELDS])
    more = ", …" if len(fields) > _MAX_LISTED_FIELDS else ""
    field = _array_field(schema, fields[:_MAX_LISTED_FIELDS])
    return ResultType(
        kind="dict",
        annotation=annotation,
        declarations=tuple(builder.declarations),
        summary=f"a dict: {listed}{more}" if fields else "a dict",
        preview=f'data["{field}"][:3]' if field else "",
        item_keys=_item_keys(schema, _properties(schema)[field]) if field else (),
    )


def _array_field(schema: Mapping[str, object], fields: list[str]) -> str:
    """Show one safe literal key only when the result guarantees an array."""
    required = schema.get("required")
    if not isinstance(required, list) or "$ref" in schema:
        return ""
    properties = _properties(schema)
    for key in fields:
        rule = properties[key]
        if (
            key.isascii()
            and key.isidentifier()
            and key in required
            and isinstance(rule, Mapping)
            and rule.get("type") == "array"
            and "$ref" not in rule
        ):
            return key
    return ""


def _local_item_definition(
    schema: Mapping[str, object], array: Mapping[str, object], item: Mapping[str, object]
) -> object:
    """Follow only a single plain #/$defs/Name reference in the root resource."""
    ref = item["$ref"]
    definitions = schema.get("$defs")
    if not isinstance(definitions, Mapping):
        return None
    # A nested resource can change the root of a local pointer (draft-04 uses id).
    if any("$id" in node or "id" in node for node in (array, item)):
        return None
    if not isinstance(ref, str) or not ref.startswith("#/$defs/"):
        return None
    name = ref.removeprefix("#/$defs/")
    return definitions.get(name) if name.isidentifier() else None


def _item_keys(schema: Mapping[str, object], array: object) -> tuple[str, ...]:
    """List safe required item keys without expanding arbitrary schema references.

    Args:
        schema (Mapping[str, object]): Root output schema.
        array (object): Array whose sample slice appears in discovery.

    Returns:
        tuple[str, ...]: Bounded keys from an inline object or one local definition.
    """
    if not isinstance(array, Mapping) or "prefixItems" in array:
        return ()
    item = array.get("items")
    if not isinstance(item, Mapping):
        return ()
    if "$ref" in item:
        item = _local_item_definition(schema, array, item)
    if not isinstance(item, Mapping) or "$ref" in item or item.get("type") != "object":
        return ()
    required = item.get("required")
    if not isinstance(required, list):
        return ()
    fields = _properties(item)
    return tuple(
        key
        for key in required[:_MAX_LISTED_FIELDS]
        if isinstance(key, str)
        and len(key) <= _MAX_LISTED_FIELD_CHARS
        and key.isascii()
        and key.isidentifier()
        and key in fields
    )


@dataclass(frozen=True, slots=True)
class ScriptReturn:
    """The discovery contract and a shorter alternative without item keys."""

    kind: Literal["text", "dict", "unwrapped"]
    hint: str
    compact: str | None = None


def script_receives(
    tool_name: str, schema: Mapping[str, object] | None, *, via_mcp_call: bool = False
) -> str:
    """Describe the script return value in the MCP catalog."""
    return script_return(tool_name, schema, via_mcp_call=via_mcp_call).hint


def script_return(
    tool_name: str, schema: Mapping[str, object] | None, *, via_mcp_call: bool
) -> ScriptReturn:
    """Build both sizes of guidance from one interpretation of the schema.

    Args:
        tool_name (str): Exact catalog name.
        schema (Mapping[str, object] | None): Target's output schema, if usable.
        via_mcp_call (bool): Whether the script must use the text-only wrapper.

    Returns:
        ScriptReturn: The result kind and guidance in order of preference.
    """
    if via_mcp_call or schema is None:
        receives = (
            "A script using mcp_call(name=the exact tool name, arguments={...}) "
            "receives the wrapper's text."
            if via_mcp_call
            else "A script calling this tool by name receives its text."
        )
        if schema is None:
            receives += " There is no output schema. Use json.loads only for documented JSON."
        return ScriptReturn("text", receives)
    returns = result_type(tool_name, schema, taken=frozenset())
    if returns is None:
        return ScriptReturn("text", "A codemode script calling it by name receives its text.")
    example = (
        f"Filter the full list locally. Sample slice `{returns.preview}`. "
        if returns.preview
        else ""
    )
    if returns.kind == "unwrapped":
        contract = (
            f"A codemode script calling it by name receives the `result` value: {returns.summary}."
        )
    else:
        contract = f"A codemode script calling it by name receives {returns.summary}, not text."
    compact = example + contract
    if not returns.item_keys:
        return ScriptReturn(returns.kind, compact)
    # Plain-text MCP descriptions truncate at the end, so put optional keys last.
    hint = f"{compact} Required item keys include {', '.join(returns.item_keys)}."
    return ScriptReturn(returns.kind, hint, compact)


def _wrapped_value(schema: Mapping[str, object]) -> Mapping[str, object] | None:
    """The schema of the one `result` field ``schema`` wraps, or None."""

    properties = _properties(schema)
    required = schema.get("required")
    if list(properties) != ["result"] or not isinstance(required, list):
        return None
    value = properties["result"]
    return value if "result" in required and isinstance(value, Mapping) else None


def _properties(schema: Mapping[str, object]) -> Mapping[str, object]:
    properties = schema.get("properties")
    return properties if isinstance(properties, Mapping) else {}


def _short(annotation: str) -> str:
    return annotation if len(annotation) <= 60 else "a structured value"


class _Builder:
    """Translates one tool's schema into an annotation and `TypedDict` declarations."""

    def __init__(self, base: str, taken: Set[str]) -> None:
        self._base = base
        self._taken = taken
        self.declarations: list[str] = []

    def annotation(self, schema: object, *, depth: int) -> str:
        """The Python type for ``schema``; `Any` where it cannot say more."""

        if not isinstance(schema, Mapping) or depth > _MAX_DEPTH:
            return "Any"
        kinds = schema.get("type")
        if isinstance(kinds, list):
            members = [self._kind(kind, schema, depth) for kind in kinds]
            return "Any" if "Any" in members or not members else " | ".join(dict.fromkeys(members))
        # Without a `type`, a schema with `properties` still accepts any value, so it
        # promises nothing a script could rely on.
        return self._kind(kinds, schema, depth)

    def _kind(self, kind: object, schema: Mapping[str, object], depth: int) -> str:
        if not isinstance(kind, str):
            return "Any"
        if kind in _SCALARS:
            return _SCALARS[kind]
        if kind == "array":
            # Positional items (`prefixItems`, or a draft-4 list) differ per index.
            if "prefixItems" in schema or isinstance(schema.get("items"), list):
                return "list[Any]"
            return f"list[{self.annotation(schema.get('items'), depth=depth + 1)}]"
        if kind == "object":
            return self._dict(schema, depth)
        return "Any"

    def _dict(self, schema: Mapping[str, object], depth: int) -> str:
        properties = _properties(schema)
        # A schema that explicitly admits other keys cannot be a closed `TypedDict`
        # without rejecting keys a valid result may carry.
        admits_other_keys = "patternProperties" in schema or schema.get(
            "additionalProperties", False
        ) not in (False, None)
        if not properties or admits_other_keys or len(self.declarations) >= _MAX_DICTS:
            return "dict[str, Any]"
        name = self._name()
        # Reserved before the fields are translated, so nested dicts number after it.
        self.declarations.append("")
        index = len(self.declarations) - 1
        required = schema.get("required")
        # Older drafts nest lists in `required`; only names count.
        required_names = (
            {name for name in required if isinstance(name, str)}
            if isinstance(required, list)
            else set()
        )
        fields = []
        for key, value in properties.items():
            if not isinstance(key, str):
                continue
            field = self.annotation(value, depth=depth + 1)
            if key not in required_names:
                field = f"NotRequired[{field}]"
            # `repr` quotes the key, so no key can change the declaration's code.
            fields.append(f"{key!r}: {field}")
        self.declarations[index] = f"{name} = TypedDict({name!r}, {{{', '.join(fields)}}})"
        return name

    def _name(self) -> str:
        count = len(self.declarations)
        name = self._base if count == 0 else f"{self._base}_{count}"
        while name in self._taken:
            name = f"_{name}"
        return name
