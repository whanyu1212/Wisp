"""How an MCP tool's output schema becomes the type a codemode script sees."""

from __future__ import annotations

import ast

import pytest

from wisp.tools.codemode.result_types import STUB_IMPORTS, result_type


def _wrapped(value: dict[str, object]) -> dict[str, object]:
    return {"type": "object", "properties": {"result": value}, "required": ["result"]}


@pytest.mark.parametrize(
    "schema",
    [None, _wrapped({"type": "string"})],
    ids=["no-schema", "wrapped-string"],
)
def test_text_tools_have_no_result_type(schema: dict[str, object] | None) -> None:
    assert result_type("t", schema, taken=frozenset()) is None


def test_wrapped_value_is_unwrapped() -> None:
    returns = result_type(
        "t", _wrapped({"type": "array", "items": {"type": "integer"}}), taken=frozenset()
    )

    assert returns is not None
    assert (returns.kind, returns.annotation, returns.declarations) == (
        "unwrapped",
        "list[int]",
        (),
    )


def test_object_becomes_typed_dict() -> None:
    schema = {
        "type": "object",
        "properties": {
            "id": {"type": "integer"},
            "owner": {"type": "object", "properties": {"login": {"type": "string"}}},
            "tags": {"type": ["array", "null"], "items": {"type": "string"}},
        },
        "required": ["id", "owner"],
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.annotation == "t_result"
    assert returns.declarations == (
        "t_result = TypedDict('t_result', {'id': int, 'owner': t_result_1, "
        "'tags': NotRequired[list[str] | None]})",
        "t_result_1 = TypedDict('t_result_1', {'login': NotRequired[str]})",
    )
    assert returns.summary == "a dict: id, owner, tags"


def test_hostile_schema_stays_valid_python() -> None:
    """Keys are quoted, and depth and size fall back to `Any`, so stubs always parse."""

    deep: dict[str, object] = {"type": "object", "properties": {"x": {"type": "integer"}}}
    for _ in range(20):
        deep = {"type": "object", "properties": {"n": deep}}
    schema = {
        "type": "object",
        "properties": {
            "a'}) \nimport os  #": {"type": "string"},
            "deep": deep,
            **{
                f"f{index}": {"type": "object", "properties": {"x": {"type": "integer"}}}
                for index in range(100)
            },
            "odd": {"anyOf": [{"type": "string"}], "$ref": "#"},
        },
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    stubs = STUB_IMPORTS + "\n".join(returns.declarations)
    tree = ast.parse(stubs)
    # Only the import and assignments: no key escaped into code of its own.
    assert all(isinstance(node, ast.ImportFrom | ast.Assign) for node in tree.body)
    assert len(returns.declarations) == 32
    assert "'odd': NotRequired[Any]" in returns.declarations[0]
    assert '"a\'}) \\nimport os  #": NotRequired[str]' in returns.declarations[0]


def test_declared_names_avoid_taken_ones() -> None:
    schema = {"type": "object", "properties": {"id": {"type": "integer"}}}

    returns = result_type("t", schema, taken=frozenset({"t_result"}))

    assert returns is not None
    assert returns.annotation == "_t_result"


@pytest.mark.parametrize(
    ("field", "annotation"),
    [
        # No `type`: any value is valid, so the script is promised nothing.
        ({"properties": {"login": {"type": "string"}}}, "NotRequired[Any]"),
        (
            {"type": "array", "prefixItems": [{"type": "string"}], "items": {"type": "integer"}},
            "NotRequired[list[Any]]",
        ),
        ({"type": "array", "items": [{"type": "string"}]}, "NotRequired[list[Any]]"),
        # Other keys are valid, so a closed `TypedDict` would reject them.
        (
            {
                "type": "object",
                "properties": {"x": {"type": "integer"}},
                "additionalProperties": {"type": "integer"},
            },
            "NotRequired[dict[str, Any]]",
        ),
        (
            {
                "type": "object",
                "properties": {"x": {"type": "integer"}},
                "patternProperties": {"^y": {"type": "integer"}},
            },
            "NotRequired[dict[str, Any]]",
        ),
    ],
    ids=["untyped-object", "prefix-items", "draft-4-tuple", "additional", "pattern"],
)
def test_loose_schemas_promise_any(field: dict[str, object], annotation: str) -> None:
    schema = {"type": "object", "properties": {"f": field}}

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.declarations[0] == f"t_result = TypedDict('t_result', {{'f': {annotation}}})"


def test_closed_object_stays_typed() -> None:
    schema = {
        "type": "object",
        "properties": {"x": {"type": "integer"}},
        "additionalProperties": False,
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.annotation == "t_result"


def test_open_result_is_plain_dict() -> None:
    schema = {
        "type": "object",
        "properties": {"fixed": {"type": "integer"}},
        "additionalProperties": True,
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert (returns.annotation, returns.declarations) == ("dict[str, Any]", ())


def test_odd_required_and_long_names_tolerated() -> None:
    """Older drafts nest lists in `required`; long or multi-line names stay out of prose."""

    schema = {
        "type": "object",
        "properties": {"a": {"type": "integer"}, "x" * 41: {"type": "integer"}, "b\nc": {}},
        "required": [["a"], "a"],
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert "'a': int," in returns.declarations[0]
    assert returns.summary == "a dict: a"


@pytest.mark.parametrize(
    ("key", "kind", "required"),
    [
        ("optional", "array", False),
        ("rows", ["array", "null"], True),
        ("value", "object", True),
        ("rows`; print(1)", "array", True),
        ("x" * 41, "array", True),
    ],
)
def test_array_preview_skips_unsafe_or_uncertain_keys(
    key: str, kind: object, required: bool
) -> None:
    from wisp.tools.codemode.result_types import script_receives

    schema = {"properties": {key: {"type": kind}}, "required": [key] if required else []}
    guidance = script_receives("t", schema)
    assert guidance and "data[" not in guidance


def test_item_hint_only_lists_safe_required_keys() -> None:
    from wisp.tools.codemode.result_types import script_receives

    keys = ["id", "bad`key", "x" * 41, "optional", "status"]
    row = {
        "type": "object",
        "properties": dict.fromkeys(keys, {}),
        "required": keys[:3] + ["status"],
    }
    hint = script_receives("t", _wrapped({"type": "array", "items": row}))
    assert "id, status" in hint
    assert all(key not in hint for key in keys[1:4])


@pytest.mark.parametrize(
    "array",
    [
        {"items": {"$ref": "https://example.org/Row"}},
        {"items": {"$ref": "#/$defs/Missing"}},
        {"items": {"$ref": "#/$defs/Loop"}},
        {"items": {"$ref": "#/$defs/Row"}, "prefixItems": [{}]},
        {"items": {"$ref": "#/$defs/Row"}, "$id": "nested"},
        {"items": {"$ref": "#/$defs/Row"}, "id": "urn:example:inner"},
        {"items": {"$ref": "#/$defs/Row", "id": "urn:example:inner"}},
    ],
)
def test_uncertain_items_keep_the_list_hint_only(array: dict[str, object]) -> None:
    from wisp.tools.codemode.result_types import script_receives

    schema = _wrapped({"type": "array", **array})
    schema["$defs"] = {
        "Row": {"type": "object", "properties": {"id": {}}, "required": ["id"]},
        "Loop": {"$ref": "#/$defs/Loop"},
    }
    hint = script_receives("t", schema)
    assert "data[:3]" in hint and "item keys" not in hint


def test_array_preview_defers_wrapped_references() -> None:
    schema = _wrapped({"type": "array", "$ref": "#/definitions/value"})
    returns = result_type("t", schema, taken=frozenset())
    assert returns is not None and not returns.preview


def test_wrapped_list_resolves_nested_defs() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Owner": {
                "type": "object",
                "properties": {"login": {"type": "string"}},
                "required": ["login"],
            },
            "Issue": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "owner": {"$ref": "#/$defs/Owner"},
                },
                "required": ["id"],
            },
        },
        **_wrapped({"type": "array", "items": {"$ref": "#/$defs/Issue"}}),
    }

    returns = result_type("issues", schema, taken=frozenset())

    assert returns is not None
    assert returns.kind == "unwrapped"
    assert returns.annotation == "list[issues_result]"
    assert returns.summary == "list[issues_result]"
    assert returns.preview == "data[:3]"
    assert returns.item_keys == ("id",)
    assert returns.declarations == (
        "issues_result = TypedDict('issues_result', "
        "{'id': int, 'owner': NotRequired[issues_result_1]})",
        "issues_result_1 = TypedDict('issues_result_1', {'login': str})",
    )


def test_shared_defs_are_deduplicated() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "User": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
            }
        },
        "type": "object",
        "properties": {f"u{index}": {"$ref": "#/$defs/User"} for index in range(40)},
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert len(returns.declarations) == 2
    assert all(
        f"'u{index}': NotRequired[t_result_1]" in returns.declarations[0] for index in range(40)
    )


def test_cyclic_and_long_def_chains_terminate() -> None:
    chain = {f"R{i}": {"$ref": f"#/$defs/R{i + 1}"} for i in range(15)}
    chain["R15"] = {"type": "string"}
    schema: dict[str, object] = {
        "$defs": {
            "Node": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "next": {"$ref": "#/$defs/Node"},
                },
                "required": ["name"],
            },
            "LoopA": {"$ref": "#/$defs/LoopB"},
            "LoopB": {"$ref": "#/$defs/LoopA"},
            **chain,
        },
        "type": "object",
        "properties": {
            "node": {"$ref": "#/$defs/Node"},
            "loop": {"$ref": "#/$defs/LoopA"},
            "chain": {"$ref": "#/$defs/R0"},
        },
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert "'loop': NotRequired[Any]" in returns.declarations[0]
    assert "'chain': NotRequired[Any]" in returns.declarations[0]
    assert "'next': NotRequired[Any]" in returns.declarations[1]


def test_deep_truncated_ref_does_not_poison_shallow_use() -> None:
    deep: dict[str, object] = {"$ref": "#/$defs/Leaf"}
    for _ in range(9):
        deep = {"type": "object", "properties": {"n": deep}}
    schema: dict[str, object] = {
        "$defs": {
            "Leaf": {
                "type": "object",
                "properties": {"ok": {"type": "boolean"}},
                "required": ["ok"],
            }
        },
        "type": "object",
        "properties": {
            "deep": deep,
            "shallow": {"$ref": "#/$defs/Leaf"},
        },
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert "'shallow': NotRequired[t_result_" in returns.declarations[0]
    assert any("'n': NotRequired[Any]" in decl for decl in returns.declarations)
    assert any("{'ok': bool}" in decl for decl in returns.declarations)


@pytest.mark.parametrize(
    ("field", "expected", "nested_decl"),
    [
        (
            {"$id": "urn:nested", "type": "array", "items": {"$ref": "#/$defs/Item"}},
            "list[Any]",
            None,
        ),
        (
            {"id": "urn:draft4", "type": "array", "items": {"$ref": "#/$defs/Item"}},
            "list[Any]",
            None,
        ),
        (
            {"$ref": "#/$defs/Anchored"},
            "t_result_2",
            "t_result_2 = TypedDict('t_result_2', {'item': NotRequired[Any]})",
        ),
        ({"$ref": "#/$defs/AnchoredRef"}, "Any", None),
        (
            {
                "$ref": "https://example.org/Item",
                "type": "object",
                "properties": {"id": {"type": "integer"}},
            },
            "Any",
            None,
        ),
    ],
    ids=[
        "nested-dollar-id",
        "nested-id",
        "def-with-id",
        "def-ref-with-id",
        "external-ref-siblings",
    ],
)
def test_id_scoped_and_non_local_refs_stay_any(
    field: dict[str, object], expected: str, nested_decl: str | None
) -> None:
    schema: dict[str, object] = {
        "$id": "urn:root",
        "$defs": {
            "Item": {
                "type": "object",
                "properties": {"id": {"type": "integer"}},
                "required": ["id"],
            },
            "Anchored": {
                "$id": "urn:inner",
                "type": "object",
                "properties": {"item": {"$ref": "#/$defs/Item"}},
            },
            "AnchoredRef": {"$id": "urn:inner-ref", "$ref": "#/$defs/Item"},
        },
        "type": "object",
        "properties": {"ok": {"$ref": "#/$defs/Item"}, "scoped": field},
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert f"'scoped': NotRequired[{expected}]" in returns.declarations[0]
    assert "'ok': NotRequired[t_result_1]" in returns.declarations[0]
    if nested_decl is not None:
        assert nested_decl in returns.declarations


def test_monty_type_checks_defs_result() -> None:
    import anyio

    from wisp.tools.codemode.sandbox import ScriptLimits, run_script

    pytest.importorskip("pydantic_monty")
    schema: dict[str, object] = {
        "$defs": {
            "Owner": {
                "type": "object",
                "properties": {"login": {"type": "string"}},
                "required": ["login"],
            },
            "Issue": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "owner": {"$ref": "#/$defs/Owner"},
                },
                "required": ["id", "owner"],
            },
        },
        **_wrapped({"type": "array", "items": {"$ref": "#/$defs/Issue"}}),
    }
    returns = result_type("issues", schema, taken=frozenset())
    assert returns is not None
    stubs = (
        STUB_IMPORTS
        + "\n".join(returns.declarations)
        + f"\nasync def issues() -> {returns.annotation}: ...\n"
    )

    async def fake_issues() -> list[dict[str, object]]:
        return [{"id": 7, "owner": {"login": "ada"}}]

    async def run(code: str):
        return await run_script(
            code, functions={"issues": fake_issues}, stubs=stubs, limits=ScriptLimits()
        )

    ok = anyio.run(run, 'rows = await issues()\nrows[0]["owner"]["login"]')
    assert ok.failure is None and ok.value == "ada"

    bad = anyio.run(run, 'rows = await issues()\nrows[0]["missing"]')
    assert bad.failure == "type"


@pytest.mark.parametrize(
    ("field", "expected"),
    [
        (
            {"$ref": "#/$defs/Base", "description": "doc", "title": "Base", "default": {}},
            "t_result_1",
        ),
        ({"$ref": "#/$defs/Base", "additionalProperties": True}, "Any"),
        ({"$ref": "#/$defs/Base", "properties": {"extra": {"type": "string"}}}, "Any"),
        ({"$ref": "#/$defs/Base", "type": ["object", "null"]}, "Any"),
    ],
    ids=["metadata-siblings", "additional-properties", "properties-sibling", "nullable-type"],
)
def test_ref_siblings_allow_metadata_only(field: dict[str, object], expected: str) -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Base": {
                "type": "object",
                "properties": {"id": {"type": "integer"}},
                "required": ["id"],
            }
        },
        "type": "object",
        "properties": {"value": field},
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert f"'value': NotRequired[{expected}]" in returns.declarations[0]


def test_root_ref_with_properties_keeps_any_and_generic_summary() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Base": {
                "type": "object",
                "properties": {"id": {"type": "integer"}},
                "required": ["id"],
            }
        },
        "$ref": "#/$defs/Base",
        "properties": {"extra": {"type": "string"}},
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.annotation == "Any"
    assert returns.declarations == ()
    assert returns.summary == "a dict"


def test_repeated_self_cyclic_defs_are_deduplicated() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Node": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "next": {"$ref": "#/$defs/Node"},
                },
                "required": ["id"],
            },
            "Other": {
                "type": "object",
                "properties": {"ok": {"type": "boolean"}},
                "required": ["ok"],
            },
        },
        "type": "object",
        "properties": {
            **{f"n{i}": {"$ref": "#/$defs/Node"} for i in range(35)},
            "other": {"$ref": "#/$defs/Other"},
        },
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert len(returns.declarations) == 3
    assert "'other': NotRequired[t_result_2]" in returns.declarations[0]
    assert returns.declarations[2] == "t_result_2 = TypedDict('t_result_2', {'ok': bool})"


def test_anyof_nullable_scalar_and_ref_fields() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Owner": {
                "type": "object",
                "properties": {"login": {"type": "string"}},
                "required": ["login"],
            }
        },
        "type": "object",
        "properties": {
            "title": {"anyOf": [{"type": "string"}, {"type": "null"}], "description": "Title"},
            "owner": {"anyOf": [{"$ref": "#/$defs/Owner"}, {"type": "null"}]},
            "score": {"type": "integer", "nullable": True},
            "mixed": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
            "constrained": {"anyOf": [{"type": "string"}, {"type": "null"}], "minLength": 1},
            "wide": {"anyOf": [{"type": "string"} for _ in range(9)]},
        },
        "required": ["title", "owner"],
    }

    returns = result_type("issue", schema, taken=frozenset())

    assert returns is not None
    assert returns.declarations == (
        "issue_result = TypedDict('issue_result', {"
        "'title': str | None, "
        "'owner': issue_result_1 | None, "
        "'score': NotRequired[int | None], "
        "'mixed': NotRequired[str | int], "
        "'constrained': NotRequired[Any], "
        "'wide': NotRequired[Any]})",
        "issue_result_1 = TypedDict('issue_result_1', {'login': str})",
    )


def test_draft7_definitions_namespace_is_resolved_and_isolated() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Item": {
                "type": "object",
                "properties": {"from_defs": {"type": "string"}},
                "required": ["from_defs"],
            }
        },
        "definitions": {
            "Item": {
                "type": "object",
                "properties": {"from_definitions": {"type": "integer"}},
                "required": ["from_definitions"],
            }
        },
        "type": "object",
        "properties": {
            "a": {"$ref": "#/$defs/Item"},
            "b": {"$ref": "#/definitions/Item"},
            "rows": {"type": "array", "items": {"$ref": "#/definitions/Item"}},
        },
        "required": ["a", "b", "rows"],
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.item_keys == ("from_definitions",)
    assert returns.declarations == (
        "t_result = TypedDict('t_result', "
        "{'a': t_result_1, 'b': t_result_2, 'rows': list[t_result_2]})",
        "t_result_1 = TypedDict('t_result_1', {'from_defs': str})",
        "t_result_2 = TypedDict('t_result_2', {'from_definitions': int})",
    )


def test_monty_type_checks_anyof_nullable_ref() -> None:
    import anyio

    from wisp.tools.codemode.sandbox import ScriptLimits, run_script

    pytest.importorskip("pydantic_monty")
    schema: dict[str, object] = {
        "$defs": {
            "Owner": {
                "type": "object",
                "properties": {"login": {"type": "string"}},
                "required": ["login"],
            }
        },
        "type": "object",
        "properties": {
            "owner": {"anyOf": [{"$ref": "#/$defs/Owner"}, {"type": "null"}]},
        },
        "required": ["owner"],
    }
    returns = result_type("get_issue", schema, taken=frozenset())
    assert returns is not None
    stubs = (
        STUB_IMPORTS
        + "\n".join(returns.declarations)
        + f"\nasync def get_issue() -> {returns.annotation}: ...\n"
    )

    async def fake_get_issue() -> dict[str, object]:
        return {"owner": {"login": "ada"}}

    async def run(code: str):
        return await run_script(
            code, functions={"get_issue": fake_get_issue}, stubs=stubs, limits=ScriptLimits()
        )

    ok = anyio.run(
        run,
        'issue = await get_issue()\nowner = issue["owner"]\n'
        'owner["login"] if owner is not None else ""',
    )
    assert ok.failure is None and ok.value == "ada"

    bad = anyio.run(
        run,
        'issue = await get_issue()\nowner = issue["owner"]\n'
        'owner["missing"] if owner is not None else ""',
    )
    assert bad.failure == "type"


def test_nullable_wrapped_and_array_previews() -> None:
    wrapped_str = result_type(
        "t", _wrapped({"type": "string", "nullable": True}), taken=frozenset()
    )
    assert wrapped_str is not None
    assert (wrapped_str.kind, wrapped_str.annotation) == ("unwrapped", "str | None")

    wrapped_arr = result_type(
        "t",
        _wrapped({"type": "array", "nullable": True, "items": {"type": "string"}}),
        taken=frozenset(),
    )
    assert wrapped_arr is not None
    assert wrapped_arr.annotation == "list[str] | None"
    assert wrapped_arr.preview == ""

    dict_arr = result_type(
        "t",
        {
            "type": "object",
            "properties": {
                "rows": {
                    "type": "array",
                    "nullable": True,
                    "items": {
                        "type": "object",
                        "properties": {"id": {"type": "string"}},
                        "required": ["id"],
                    },
                }
            },
            "required": ["rows"],
        },
        taken=frozenset(),
    )
    assert dict_arr is not None
    assert dict_arr.preview == ""
    assert dict_arr.item_keys == ()


def test_anyof_rollback_flattening_and_id_scope() -> None:
    schema: dict[str, object] = {
        "$defs": {
            "Item": {
                "type": "object",
                "properties": {"id": {"type": "integer"}},
                "required": ["id"],
            }
        },
        "type": "object",
        "properties": {
            "dead": {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {"a": {"type": "string"}},
                        "required": ["a"],
                    },
                    {},
                ]
            },
            "flat": {"anyOf": [{"type": "string", "nullable": True}, {"type": "null"}]},
            "scoped": {
                "$id": "urn:nested",
                "anyOf": [{"$ref": "#/$defs/Item"}, {"type": "null"}],
            },
        },
        "required": ["dead", "flat", "scoped"],
    }

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.declarations == (
        "t_result = TypedDict('t_result', {'dead': Any, 'flat': str | None, 'scoped': Any})",
    )


def test_anyof_preserves_nested_bracketed_unions() -> None:
    schema = _wrapped(
        {
            "anyOf": [
                {"type": "array", "items": {"type": ["string", "null"]}},
                {"type": "array", "items": {"type": ["integer", "null"]}},
            ]
        }
    )

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.annotation == "list[str | None] | list[int | None]"
    ast.parse(STUB_IMPORTS + f"async def t() -> {returns.annotation}: ...\n")


@pytest.mark.parametrize("with_type", [False, True], ids=["no-root-type", "root-type-object"])
def test_root_anyof_object_union_preserves_typed_dicts(with_type: bool) -> None:
    schema: dict[str, object] = {
        "anyOf": [
            {
                "type": "object",
                "properties": {"ok": {"type": "boolean"}, "value": {"type": "integer"}},
                "required": ["ok", "value"],
            },
            {
                "type": "object",
                "properties": {"ok": {"type": "boolean"}, "error": {"type": "string"}},
                "required": ["ok", "error"],
            },
        ]
    }
    if with_type:
        schema["type"] = "object"

    returns = result_type("t", schema, taken=frozenset())

    assert returns is not None
    assert returns.kind == "dict"
    assert returns.annotation == "t_result | t_result_1"
    assert returns.declarations == (
        "t_result = TypedDict('t_result', {'ok': bool, 'value': int})",
        "t_result_1 = TypedDict('t_result_1', {'ok': bool, 'error': str})",
    )
    ast.parse(
        STUB_IMPORTS
        + "\n".join(returns.declarations)
        + f"\nasync def t() -> {returns.annotation}: ...\n"
    )
