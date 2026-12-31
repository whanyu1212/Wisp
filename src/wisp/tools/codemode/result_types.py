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
_MAX_DEPTH = 10
_MAX_DICTS = 32
_MAX_UNION_MEMBERS = 8
# The most top-level fields the codemode description names for one tool, and the
# longest name it shows: names come from the server, unbounded.
_MAX_LISTED_FIELDS = 12
_MAX_LISTED_FIELD_CHARS = 40

# Metadata keywords that may sit beside `$ref` without altering the allowed type.
_REF_METADATA_KEYS = frozenset(
    {
        "$ref",
        "description",
        "title",
        "default",
        "examples",
        "$comment",
        "deprecated",
        "readOnly",
        "writeOnly",
    }
)
_ROOT_REF_METADATA_KEYS = _REF_METADATA_KEYS | {"$defs", "definitions", "$id", "id", "$schema"}
_ANYOF_METADATA_KEYS = (_REF_METADATA_KEYS - {"$ref"}) | {"anyOf"}
_ROOT_ANYOF_METADATA_KEYS = _ANYOF_METADATA_KEYS | {"$defs", "definitions", "$id", "id", "$schema"}

_DefNamespace = TypeAliasType("_DefNamespace", Literal["$defs", "definitions"])
_DefKey = TypeAliasType("_DefKey", tuple[_DefNamespace, str])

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
    raw_defs = schema.get("$defs")
    raw_definitions = schema.get("definitions")
    builder = _Builder(
        f"{tool_name}_result",
        taken,
        defs=raw_defs if isinstance(raw_defs, Mapping) else {},
        definitions=raw_definitions if isinstance(raw_definitions, Mapping) else {},
    )
    wrapped = _wrapped_value(schema)
    if wrapped is not None:
        if wrapped.get("type") == "string" and wrapped.get("nullable") is not True:
            return None
        annotation = builder.annotation(wrapped, depth=0)
        array = (
            wrapped.get("type") == "array"
            and wrapped.get("nullable") is not True
            and "$ref" not in wrapped
            and "$ref" not in schema
        )
        return ResultType(
            kind="unwrapped",
            annotation=annotation,
            declarations=tuple(builder.declarations),
            summary=_short(annotation),
            preview="data[:3]" if array else "",
            item_keys=_item_keys(schema, wrapped) if array else (),
        )
    annotation = builder.annotation(
        schema if ("$ref" in schema or "anyOf" in schema) else {**schema, "type": "object"},
        depth=0,
        is_root=True,
    )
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
        summary=(
            f"a dict: {listed}{more}"
            if fields and "$ref" not in schema and "anyOf" not in schema
            else "a dict"
        ),
        preview=f'data["{field}"][:3]' if field else "",
        item_keys=_item_keys(schema, _properties(schema)[field]) if field else (),
    )


def _array_field(schema: Mapping[str, object], fields: list[str]) -> str:
    """Show one safe literal key only when the result guarantees an array."""
    required = schema.get("required")
    if not isinstance(required, list) or "$ref" in schema or "anyOf" in schema:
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
            and rule.get("nullable") is not True
            and "$ref" not in rule
        ):
            return key
    return ""


def _local_def_ref(ref: object) -> _DefKey | None:
    if not isinstance(ref, str):
        return None
    namespace: _DefNamespace
    if ref.startswith("#/$defs/"):
        namespace = "$defs"
        name = ref.removeprefix("#/$defs/")
    elif ref.startswith("#/definitions/"):
        namespace = "definitions"
        name = ref.removeprefix("#/definitions/")
    else:
        return None
    return (namespace, name) if name.isidentifier() else None


def _local_item_definition(
    schema: Mapping[str, object], array: Mapping[str, object], item: Mapping[str, object]
) -> object:
    """Follow only a single plain #/$defs/Name or #/definitions/Name reference."""
    # A nested resource can change the root of a local pointer (draft-04 uses id).
    if any("$id" in node or "id" in node for node in (array, item)):
        return None
    parsed = _local_def_ref(item["$ref"])
    if parsed is None:
        return None
    namespace, name = parsed
    definitions = schema.get(namespace)
    return definitions.get(name) if isinstance(definitions, Mapping) else None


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


def _split_top_level_union(annotation: str) -> list[str]:
    """Split a Python union annotation on top-level `` | `` without breaking brackets."""

    parts: list[str] = []
    bracket_depth = 0
    start = 0
    index = 0
    length = len(annotation)
    while index < length:
        char = annotation[index]
        if char == "[":
            bracket_depth += 1
        elif char == "]":
            bracket_depth = max(0, bracket_depth - 1)
        elif bracket_depth == 0 and annotation.startswith(" | ", index):
            parts.append(annotation[start:index])
            index += 3
            start = index
            continue
        index += 1
    parts.append(annotation[start:])
    return parts


class _Builder:
    """Translates one tool's schema into an annotation and `TypedDict` declarations."""

    def __init__(
        self,
        base: str,
        taken: Set[str],
        *,
        defs: Mapping[str, object],
        definitions: Mapping[str, object],
    ) -> None:
        self._base = base
        self._taken = taken
        self._namespaces: dict[_DefNamespace, Mapping[str, object]] = {
            "$defs": defs,
            "definitions": definitions,
        }
        self._active_refs: list[_DefKey] = []
        self._active_cycles: list[set[_DefKey]] = []
        self._ref_annotations: dict[_DefKey, str] = {}
        self._truncations = 0
        self.declarations: list[str] = []

    def annotation(
        self,
        schema: object,
        *,
        depth: int,
        is_root: bool = False,
        root_scope: bool = True,
    ) -> str:
        """The Python type for ``schema``; `Any` where it cannot say more."""

        if not isinstance(schema, Mapping):
            return "Any"
        if depth > _MAX_DEPTH:
            self._truncations += 1
            return "Any"
        # A nested resource re-anchors local JSON pointers (draft-04 uses `id`).
        if not is_root and ("$id" in schema or "id" in schema):
            root_scope = False
        if "$ref" in schema:
            allowed = _ROOT_REF_METADATA_KEYS if is_root else _REF_METADATA_KEYS
            # Refuse constraint siblings rather than narrowing the stub past what they allow.
            if not allowed.issuperset(schema):
                return "Any"
            return self._resolve_ref(schema["$ref"], depth=depth, root_scope=root_scope)
        if "anyOf" in schema:
            allowed = _ROOT_ANYOF_METADATA_KEYS if is_root else _ANYOF_METADATA_KEYS
            if is_root and schema.get("type") == "object":
                allowed = allowed | {"type"}
            if not allowed.issuperset(schema):
                return "Any"
            return self._any_of(schema["anyOf"], depth=depth, root_scope=root_scope)
        kinds = schema.get("type")
        if isinstance(kinds, list):
            members = [self._kind(kind, schema, depth, root_scope=root_scope) for kind in kinds]
            result = (
                "Any" if "Any" in members or not members else " | ".join(dict.fromkeys(members))
            )
        else:
            # Without a `type`, a schema with `properties` still accepts any value, so it
            # promises nothing a script could rely on.
            result = self._kind(kinds, schema, depth, root_scope=root_scope)
        if (
            schema.get("nullable") is True
            and result not in ("Any", "None")
            and "None" not in _split_top_level_union(result)
        ):
            return f"{result} | None"
        return result

    def _any_of(self, variants: object, *, depth: int, root_scope: bool) -> str:
        if not isinstance(variants, list) or not 1 <= len(variants) <= _MAX_UNION_MEMBERS:
            return "Any"
        decl_mark = len(self.declarations)
        trunc_mark = self._truncations
        cache_mark = set(self._ref_annotations)
        cycles_mark = set(self._active_cycles[-1]) if self._active_cycles else None
        parts: list[str] = []
        for variant in variants:
            member = self.annotation(variant, depth=depth + 1, root_scope=root_scope)
            if member == "Any":
                del self.declarations[decl_mark:]
                self._truncations = trunc_mark
                for key in set(self._ref_annotations) - cache_mark:
                    del self._ref_annotations[key]
                if cycles_mark is not None:
                    self._active_cycles[-1] = cycles_mark
                return "Any"
            parts.extend(_split_top_level_union(member))
        return " | ".join(dict.fromkeys(parts))

    def _resolve_ref(self, ref: object, *, depth: int, root_scope: bool) -> str:
        if not root_scope:
            return "Any"
        key = _local_def_ref(ref)
        if key is None:
            return "Any"
        cached = self._ref_annotations.get(key)
        if cached is not None:
            return cached
        if key in self._active_refs:
            self._active_cycles[-1].add(key)
            return "Any"
        namespace, name = key
        target = self._namespaces[namespace].get(name)
        if target is None:
            return "Any"
        before = self._truncations
        self._active_refs.append(key)
        self._active_cycles.append(set())
        try:
            resolved = self.annotation(target, depth=depth + 1, root_scope=True)
        finally:
            cycles = self._active_cycles.pop()
            self._active_refs.pop()
        # A self-cycle is closed within `key`, so it can still be deduplicated.
        cycles.discard(key)
        if self._active_cycles:
            self._active_cycles[-1].update(cycles)
        if self._truncations == before and not cycles:
            self._ref_annotations[key] = resolved
        return resolved

    def _kind(
        self, kind: object, schema: Mapping[str, object], depth: int, *, root_scope: bool
    ) -> str:
        if not isinstance(kind, str):
            return "Any"
        if kind in _SCALARS:
            return _SCALARS[kind]
        if kind == "array":
            # Positional items (`prefixItems`, or a draft-4 list) differ per index.
            if "prefixItems" in schema or isinstance(schema.get("items"), list):
                return "list[Any]"
            items = self.annotation(schema.get("items"), depth=depth + 1, root_scope=root_scope)
            return f"list[{items}]"
        if kind == "object":
            return self._dict(schema, depth, root_scope=root_scope)
        return "Any"

    def _dict(self, schema: Mapping[str, object], depth: int, *, root_scope: bool) -> str:
        properties = _properties(schema)
        # A schema that explicitly admits other keys cannot be a closed `TypedDict`
        # without rejecting keys a valid result may carry.
        admits_other_keys = "patternProperties" in schema or schema.get(
            "additionalProperties", False
        ) not in (False, None)
        if not properties or admits_other_keys:
            return "dict[str, Any]"
        if len(self.declarations) >= _MAX_DICTS:
            self._truncations += 1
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
            field = self.annotation(value, depth=depth + 1, root_scope=root_scope)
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
