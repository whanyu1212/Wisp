"""Generate the Blood reader from the canonical live event schema (Python 3.11+)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any, NamedTuple

HERE = Path(__file__).resolve().parent
SCHEMA = HERE.parent / "schemas/live-rpc/events.schema.json"
Schema = dict[str, Any]
FAILS = "fails { std.json.Bad, RpcError }"
JSON_ONLY = "fails { std.json.Bad }"
COPY_TYPES = {"i64", "f64", "bool", "Option<i64>", "Option<f64>", "Option<bool>"}

# Match complete patterns so a change to the wire constraints requires review.
_SEGMENT = r"[^/\\\x00-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]+"
_PATH = rf"^(?!(?:.*\/)?\.\.?(?:\/|$)){_SEGMENT}(?:/{_SEGMENT})*(?![\s\S])"
_DECIMAL = r"^(?:[+]?(?:\d+(?:\.\d*)?|\.\d+)|-0+(?:\.0*)?)(?:[eE][+-]?\d+)?(?![\s\S])"
PATTERNS = {
    _PATH: "wire_path(value)",
    rf"(?:^(?![\s\S])|{_PATH})": "value.is_empty() || wire_path(value)",
    r"^[0-9a-f]{64}$": "wire_digest(value)",
    r"^[a-z_]+$": "wire_setting(value)",
    r"^[/:]": 'value.starts_with("/") || value.starts_with(":")',
    r"^[a-z0-9]+(?:-[a-z0-9]+)*(?::[a-z0-9]+(?:-[a-z0-9]+)*)?$": "wire_skill(value)",
    _DECIMAL: "wire_decimal(value)",
}


def require(condition: bool, detail: str) -> None:
    if not condition:
        raise ValueError(f"unsupported live event schema: {detail}")


def keys(schema: Schema, *allowed: str) -> None:
    extra = schema.keys() - {"description", "title", *allowed}
    require(not extra, f"keywords {sorted(extra)}")


def reference(ref: str) -> str:
    require(ref.startswith("#/$defs/"), ref)
    return ref.removeprefix("#/$defs/")


def check(predicate: str) -> str:
    return f"    if !({predicate}) {{ fail .Invalid }}"


def predicate(rule: Schema, nullable: set[str], expr: str = "record") -> str:
    """Compile the bundle's conditional constraints against default-filled fields."""
    if expr != "record" and "not" not in rule:
        return field_predicate(rule, expr, expr in nullable)
    terms: list[str] = []
    for key, value in rule.items():
        if key == "properties":
            terms.extend(predicate(v, nullable, f"{expr}.{k}") for k, v in value.items())
        elif key == "not":
            terms.append(f"!({predicate(value, nullable, expr)})")
        elif key == "if":
            test = predicate(value, nullable, expr)
            yes = predicate(rule["then"], nullable, expr)
            no = predicate(rule["else"], nullable, expr) if "else" in rule else "true"
            terms.append(f"if {test} {{ {yes} }} else {{ {no} }}")
        elif key in {"then", "else"} and "if" in rule:
            continue
        elif key == "required" and set(value) <= rule.get("properties", {}).keys():
            # Every property is present after filling literal defaults.
            continue
        else:
            raise ValueError(f"unsupported conditional constraint: {key}")
    return terms[0] if len(terms) == 1 else " && ".join(f"({term})" for term in terms)


def field_predicate(rule: Schema, expr: str, nullable: bool) -> str:
    if nullable and rule == {"type": "null"}:
        return f"{expr}.is_none()"
    if nullable and rule == {"type": "string", "pattern": r"\S"}:
        return f"({expr} is .Some(msg) && !msg.trim().is_empty())"
    if rule.keys() == {"const"}:
        literal = json.dumps(rule["const"])
        if nullable:
            literal = f".Some({literal})"
        return f"{expr} == {literal}"
    if rule.keys() == {"minimum"}:
        return f"{expr} >= {rule['minimum']}"
    if rule.keys() == {"minItems"}:
        return f"{expr}.len() >= {rule['minItems']}"
    if rule.keys() == {"maxItems"}:
        return f"{expr}.len() <= {rule['maxItems']}"
    raise ValueError(f"unsupported conditional constraint on {expr}: {sorted(rule)}")


def invariant(rule: Schema) -> str:
    """Translate Wisp's extensions to JSON Schema."""
    match rule["kind"]:
        case "value-equals-prefixed-property":
            prefix = rule["prefix"]
            source = rule["source_property"]
            return f'record.{rule["value_property"]} == "{prefix}${{record.{source}}}"'
        case "properties-not-equal":
            return f"record.{rule['left_property']} != record.{rule['right_property']}"
        case "boolean-reports-property-change":
            changed = f"record.{rule['current_property']} != record.{rule['previous_property']}"
            return f"record.{rule['boolean_property']} == ({changed})"
        case "array-length-at-most-property":
            size = f"record.{rule['array_property']}.len().to_i64()"
            return f"{size} <= record.{rule['maximum_property']}"
        case "array-item-property-unique":
            require(rule["item_property"] == "entry_id", "unique item property")
            return f"unique_entry_ids(record.{rule['array_property']})"
        case "value-equals-last-array-item-property":
            items = f"record.{rule['array_property']}"
            last = f"{items}[{items}.len() - 1].{rule['item_property']}"
            return (
                f"!record.{rule['when_property']} || (!{items}.is_empty() && "
                f"record.{rule['value_property']} == .Some({last}.clone()))"
            )
        case other:
            raise ValueError(f"unsupported cross-field invariant: {other}")


class Reader(NamedTuple):
    kind: str
    function: str
    errors: str = FAILS


class Generator:
    def __init__(self, definitions: dict[str, Schema]) -> None:
        self.definitions = definitions
        self.readers: dict[str, Reader] = {}
        self.blocks = ["namespace wisp\n\n// Generated by generate_events.py. Do not edit."]

    def reader(self, schema: Schema) -> Reader:
        """Share one typed decoder per distinct field shape."""
        shape = {k: v for k, v in schema.items() if k not in {"default", "title", "description"}}
        if "$ref" in shape:
            keys(shape, "$ref")
            name = reference(shape["$ref"])
            require(name in self.definitions, name)
            target = self.definitions[name]
            if "properties" in target:
                return Reader("Wire" + name, "read_" + name)
            return self.reader(target)
        signature = json.dumps(shape, sort_keys=True)
        if signature not in self.readers:
            kind, body, errors = self.field_reader(shape)
            fn = f"read_field_{len(self.readers)}"
            self.blocks.append(f"fn {fn}(doc: std.json.Cursor) -> {kind} {errors} {{\n{body}\n}}")
            self.readers[signature] = Reader(kind, fn, errors)
        return self.readers[signature]

    def field_reader(self, shape: Schema) -> tuple[str, str, str]:
        if "anyOf" in shape:
            keys(shape, "anyOf")
            require(bool(shape["anyOf"]), "empty anyOf")
            first, *rest = shape["anyOf"]
            kind, read, errors = self.reader(first)
            if not rest:
                return kind, f"    {read}(doc)?", errors
            require(rest == [{"type": "null"}], "anyOf")
            optional = f"    if doc.kind()? is .Null {{ return .None }}\n    .Some({read}(doc)?)"
            return f"Option<{kind}>", optional, errors
        require("type" in shape, f"field keywords {sorted(shape)}")
        if shape["type"] == "array":
            keys(shape, "type", "items", "minItems", "maxItems")
            kind, read, errors = self.reader(shape["items"])
            body = [
                f"    let values: Vec<{kind}> = []",
                "    let items = doc",
                "    while items.next_elem()? is .Some(item) {",
            ]
            if "maxItems" in shape:
                body.append("    " + check(f"values.len() < {shape['maxItems']}"))
            body.extend([f"        values.push({read}(item)?)", "    }"])
            if "minItems" in shape:
                body.append(check(f"values.len() >= {shape['minItems']}"))
            if "minItems" in shape or "maxItems" in shape:
                errors = FAILS
            return f"Vec<{kind}>", "\n".join([*body, "    values"]), errors
        if shape["type"] == "object":
            keys(shape, "type", "additionalProperties")
            members = shape["additionalProperties"]
            if members is True:
                return "WireArguments", "    wire_arguments(doc)?", FAILS
            require(members == {"type": "array", "items": {"type": "string"}}, "map values")
            return "Vec<WireBinding>", "    wire_bindings(doc)?", JSON_ONLY
        return scalar_reader(shape)

    def record(self, name: str, schema: Schema) -> None:
        """Scan each object once, then decode present fields or their schema defaults."""
        keys(
            schema,
            "properties",
            "type",
            "additionalProperties",
            "required",
            "allOf",
            "x-wisp-cross-field-invariants",
        )
        require(schema["additionalProperties"] is False and schema["type"] == "object", name)
        props = schema["properties"]
        fields = []
        copy = len(props) <= 4
        nullable: set[str] = set()
        declarations = []
        cases = []
        reads = [f"    let record = Wire{name} {{"]
        for key, prop in props.items():
            kind, read, _ = self.reader(prop)
            copy = copy and kind in COPY_TYPES
            if kind.startswith("Option<"):
                nullable.add(f"record.{key}")
            fields.append(f"    r#{key}: {kind},")
            declarations.append(f"    let f_{key}: Option<{kind}> = .None")
            cases.append(f'            "{key}" => f_{key} = .Some({read}(field.value)?),')
            if "default" in prop and key != "type":
                default = json.dumps(prop["default"])
                fallback = f'{read}(std.json.Cursor.new(r#"{default}"#))?'
            else:
                require(key in schema["required"], f"{name}.{key} has no default")
                fallback = "fail .Invalid"
            value = f"match move f_{key} {{ .Some(v) => move v, .None => {fallback} }}"
            reads.append(f"        r#{key}: {value},")
        reads.append("    }")
        reads.extend(check(predicate(rule, nullable)) for rule in schema.get("allOf", []))
        reads.extend(
            check(invariant(rule)) for rule in schema.get("x-wisp-cross-field-invariants", [])
        )
        derive = "@derive(Copy)\n" if copy else ""
        self.blocks.append("\n".join([f"{derive}struct Wire{name} {{", *fields, "}"]))
        signature = f"fn read_{name}(doc: std.json.Cursor) -> Wire{name} {FAILS} {{"
        self.blocks.append(
            "\n".join(
                [
                    signature,
                    *declarations,
                    "    let items = doc",
                    "    while items.next_field()? is .Some(field) {",
                    "        match field.key_str()? {",
                    *cases,
                    "            _ => fail .Invalid,",
                    "        }",
                    "    }",
                    *reads,
                    "    record",
                    "}",
                ]
            )
        )

    def generate(self, schema: Schema) -> str:
        keys(schema, "$schema", "$defs", "discriminator", "oneOf", "x-wisp-conformance-fixtures")
        for name, definition in self.definitions.items():
            if "properties" in definition:
                self.record(name, definition)
            else:
                self.reader(definition)
        tags = schema["discriminator"]
        require(tags["propertyName"] == "type", "discriminator")
        mapping = tags["mapping"]
        require(set(mapping) == schema["x-wisp-conformance-fixtures"].keys(), "canonical tags")
        require(
            sorted(schema["oneOf"], key=lambda item: item["$ref"])
            == [{"$ref": ref} for ref in sorted(mapping.values())],
            "oneOf",
        )
        variants = ["enum LiveEvent {"]
        dispatch = [
            f"fn read_event(doc: std.json.Cursor) -> LiveEvent {FAILS} {{",
            '    match doc.field("type")?.as_str()? {',
        ]
        for tag, ref in mapping.items():
            name = reference(ref)
            require(self.definitions[name]["properties"]["type"]["const"] == tag, name)
            variants.append(f"    {name} {{ event: Wire{name} }},")
            dispatch.append(f'        "{tag}" => .{name}(read_{name}(doc)?),')
        self.blocks.append("\n".join([*variants, "}"]))
        self.blocks.append("\n".join([*dispatch, "        _ => fail .Invalid,", "    }", "}"]))
        return "\n\n".join(self.blocks) + "\n"


def scalar_reader(shape: Schema) -> tuple[str, str, str]:
    if shape["type"] == "string":
        keys(shape, "type", "format", "pattern", "enum", "const", "minLength", "maxLength")
        if shape.get("format") == "date-time":
            keys(shape, "type", "format")
            return "std.time.Timestamp", "    wire_timestamp(doc)?", FAILS
        require(shape.get("format", "path") == "path", "string format")
        kind = "str"
    else:
        keys(shape, "type", "minimum", "maximum", "exclusiveMinimum", "const")
        types = {"boolean": "bool", "integer": "i64", "number": "f64"}
        require(shape["type"] in types, f"scalar type {shape['type']}")
        kind = types[shape["type"]]
    if shape.keys() <= {"type", "format"}:
        return kind, f"    doc.as_{kind}()?", JSON_ONLY
    body = [f"    let value = doc.as_{kind}()?"]
    if "enum" in shape:
        body.append(f"    let choices: Vec<str> = {json.dumps(shape['enum'])}")
        body.append(check("choices.contains(value)"))
    if "const" in shape:
        body.append(check(f"value == {json.dumps(shape['const'])}"))
    if "pattern" in shape:
        require(shape["pattern"] in PATTERNS, "string pattern")
        body.append(check(PATTERNS[shape["pattern"]]))
    if "minLength" in shape or "maxLength" in shape:
        body.append("    let size = wire_length(value)")
    for key, op in (
        ("minimum", ">="),
        ("exclusiveMinimum", ">"),
        ("maximum", "<="),
        ("minLength", ">="),
        ("maxLength", "<="),
    ):
        if key in shape:
            var = "size" if key.endswith("Length") else "value"
            bound = float(shape[key]) if kind == "f64" else shape[key]
            body.append(check(f"{var} {op} {bound}"))
    return kind, "\n".join([*body, "    value"]), FAILS


if __name__ == "__main__":
    bundle = json.loads(SCHEMA.read_text(encoding="utf-8"))
    source = Generator(bundle["$defs"]).generate(bundle)
    (HERE / "event_records.blood").write_text(source, encoding="utf-8")
