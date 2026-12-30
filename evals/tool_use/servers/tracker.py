"""Synthetic issue lookups with open selections and a non-identifier retrieval tool."""

from __future__ import annotations

import json

from typing_extensions import TypedDict

from evals.tool_use.servers.model import Arguments, Catalog, Parameter, Reply, structured_tool

_DEFINITION = """type Issue = {
  properties: {
    id: string;
    parentIssue: Entity<Issue, "ref">;
    statusType: "started" | "canceled"; // Filter: StatusTypeBlockFilter
  };
};
type EqualValueOperators<T> = { $is?: T; $not?: T };
type StatusTypeBlockFilter = EqualValueOperators<OneOrMany<"started" | "canceled">>;"""


class _Schema(TypedDict):
    entityTypes: list[dict[str, str]]


class _Reference(TypedDict):
    id: str


class _Issue(_Reference):
    parentIssue: _Reference


class _Rows(TypedDict):
    issues: list[_Issue]


class _Parent(_Reference):
    identifier: str


def _describe(arguments: Arguments) -> Reply:
    if arguments.get("types") != ["Issue"]:
        return Reply("Describe the Issue type.", None)
    value = {"entityTypes": [{"name": "Issue", "definition": _DEFINITION}]}
    return Reply(json.dumps(value), value)


def _issues(arguments: Arguments) -> Reply:
    filters = arguments.get("filter")
    if isinstance(filters, dict) and "id" in filters:
        return Reply("Unsupported filter field $.id. Filterable fields: statusType", None)
    if filters not in (
        {"statusType": {"$not": "canceled"}},
        {"statusType": {"$not": ["canceled"]}},
        {"statusType": {"$is": "started"}},
        {"statusType": {"$is": ["started"]}},
    ):
        expression = filters.get("statusType") if isinstance(filters, dict) else None
        if isinstance(expression, dict):
            for operator in ("$nin", "$eq", "$neq"):
                if operator in expression:
                    return Reply(
                        f"$.statusType: Unsupported operator {operator} for StatusTypeBlockFilter. "
                        "{ $is?: T; $not?: T }",
                        None,
                    )
        return Reply("Use a statusType filter that excludes canceled issues.", None)
    selection = arguments.get("select")
    if isinstance(selection, dict) and "parent" in selection:
        return Reply(
            "Invalid selection:\n- 'Issue' has no field 'parent'. "
            "Available fields: id, parentIssue",
            None,
        )
    if selection != {"id": True, "parentIssue": {"select": {"id": True}}}:
        return Reply("Select only id and the parent relationship with its nested id.", None)
    value = {"issues": [{"id": "issue-380", "parentIssue": {"id": "issue-716"}}]}
    return Reply(json.dumps(value), value)


def _retrieve(arguments: Arguments) -> Reply:
    if arguments.get("id") != "issue-716":
        return Reply("Unknown parent ID.", None)
    value = {"id": "issue-716", "identifier": "GEM-842"}
    return Reply(json.dumps(value), value)


TRACKER = Catalog(
    reject_text_errors=True,
    parameters=(),
    tools=(
        structured_tool(
            "DescribeEntityTypes",
            "Describe supported fields and filter operators for types such as Issue.",
            _describe,
            _Schema,
            (Parameter("types", "string_list"),),
        ),
        structured_tool(
            "ListIssues",
            "List project issues. Inspect DescribeEntityTypes for Issue fields and "
            "supported filters. Use true for scalar fields and a nested select for relationships.",
            _issues,
            _Rows,
            (Parameter("filter", "mapping"), Parameter("select", "mapping")),
        ),
        structured_tool(
            "retrieve-issue",
            "Retrieve an Issue by ID to get its identifier.",
            _retrieve,
            _Parent,
            (Parameter("id"),),
        ),
    ),
)
