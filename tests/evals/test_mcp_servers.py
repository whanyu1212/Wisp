"""Synthetic MCP servers for the MCP tasks (`evals.tool_use.servers`)."""

from __future__ import annotations

import sys
from pathlib import Path

import anyio
import pytest

from evals.tool_use.runner import McpResults, mcp_settings, mcp_tool_names
from evals.tool_use.servers.catalogs import (
    CATALOGS,
    INVOICE_ID,
    LIVE_TOTAL,
    REORDER_POINT,
    REORDER_SKU,
    REORDER_WAREHOUSE,
)
from evals.tool_use.task_definitions import Task, select_tasks
from wisp.config.settings import WispSettings
from wisp.runtime.extensions import build_runtime
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolResult

_MCP_TASKS = select_tasks(tags=["mcp"])


def _solution(task_id: str) -> str:
    task = next(task for task in _MCP_TASKS if task.id == task_id)
    return (task.folder / "solution" / "ANSWER.txt").read_text(encoding="utf-8").strip()


def test_answers_come_from_catalogs() -> None:
    policy = CATALOGS["inventory"].tools[0]
    billing_totals = {
        name: CATALOGS[name].tools[0].respond({"invoice_id": INVOICE_ID})
        for name in ("billing", "billing-legacy", "billing-sandbox")
    }

    assert policy.name == "get_reorder_policy"
    answer = policy.respond({"sku": REORDER_SKU, "warehouse": REORDER_WAREHOUSE.title()})
    assert f"reorder point {REORDER_POINT} units" in answer
    assert _solution("mcp-pick-tool") == str(REORDER_POINT)
    assert _solution("mcp-similar-servers") == LIVE_TOTAL
    assert LIVE_TOTAL in billing_totals["billing"]
    assert not any(LIVE_TOTAL in text for name, text in billing_totals.items() if name != "billing")


def test_inventory_decoys_differ() -> None:
    target = {"sku": REORDER_SKU, "warehouse": REORDER_WAREHOUSE}
    decoys = {tool.name: tool.respond(target) for tool in CATALOGS["inventory"].tools[1:]}

    assert not [name for name, text in decoys.items() if f" {REORDER_POINT} " in text]


@pytest.mark.parametrize("sku", [REORDER_SKU, " a-1172 "])
def test_reorder_point_ignores_spelling(sku: str) -> None:
    policy = CATALOGS["inventory"].tools[0]

    assert f"reorder point {REORDER_POINT} units" in policy.respond(
        {"sku": sku, "warehouse": " Lisbon"}
    )


def test_inventory_has_fifty_tools() -> None:
    names = CATALOGS["inventory"].tool_names

    assert len(names) == len(set(names)) == 50


@pytest.mark.process
@pytest.mark.parametrize("task", _MCP_TASKS, ids=[task.id for task in _MCP_TASKS])
def test_servers_start_through_wisp(task: Task, tmp_path: Path) -> None:
    servers = WispSettings.model_validate(mcp_settings(task, sys.executable)).mcp_servers

    async def check_server() -> None:
        runtime = await build_runtime(mcp_servers=servers or ())
        try:
            assert set(mcp_tool_names(task)) <= set(runtime.tools.names())
            if task.id == "mcp-pick-tool":
                tool = runtime.tools.get("mcp__inventory__get_reorder_policy")
                result = await tool.run(
                    {"sku": REORDER_SKU, "warehouse": "Lisbon"}, ToolContext(cwd=tmp_path)
                )
                assert f"reorder point {REORDER_POINT} units" in result.text
        finally:
            await runtime.aclose()

    anyio.run(check_server)


def test_triage_answer_comes_from_devhub() -> None:
    from evals.tool_use.servers.devhub import TRIAGE_CHECK, TRIAGE_ISSUE, TRIAGE_PR

    task = next(task for task in _MCP_TASKS if task.id == "mcp-triage")
    lines = (task.folder / "solution" / "TRIAGE.md").read_text(encoding="utf-8").splitlines()

    assert lines == [f"issue: {TRIAGE_ISSUE}", f"pr: {TRIAGE_PR}", f"check: {TRIAGE_CHECK}"]
    tools = {tool.name: tool for tool in CATALOGS["devhub"].tools}
    issues = tools["list_issues"].respond(
        {"owner": "acme", "repo": "web", "labels": ["regression"]}
    )
    assert issues.splitlines()[0].startswith(f"#{TRIAGE_ISSUE} [open]")
    fixes = tools["search_issues_and_pull_requests"].respond({"query": f"#{TRIAGE_ISSUE}"})
    assert f"#{TRIAGE_PR} [open]" in fixes
    checks = tools["list_check_runs_for_pull_request"].respond(
        {"owner": "acme", "repo": "web", "pull_number": TRIAGE_PR}
    )
    assert f"{TRIAGE_CHECK}: failure" in checks


def test_devhub_is_a_large_catalog() -> None:
    names = CATALOGS["devhub"].tool_names

    assert len(names) == len(set(names)) >= 90


@pytest.mark.process
def test_structured_results_through_wisp(tmp_path: Path) -> None:
    """A structured server adds the tool's own value; the text is unchanged.

    A text server's tools still carry the MCP SDK's output schema for a string,
    whose value is the text wrapped in `result`, which codemode returns as text.
    """

    task = next(task for task in _MCP_TASKS if task.id == "mcp-triage")
    arguments = {"owner": "acme", "repo": "web", "pull_number": 418}

    async def call(results: McpResults) -> ToolResult:
        settings = mcp_settings(task, sys.executable, results=results)
        servers = WispSettings.model_validate(settings).mcp_servers
        runtime = await build_runtime(mcp_servers=servers or ())
        try:
            tool = runtime.tools.get("mcp__devhub__list_check_runs_for_pull_request")
            return await tool.run(arguments, ToolContext(cwd=tmp_path))
        finally:
            await runtime.aclose()

    text = anyio.run(call, "text")
    structured = anyio.run(call, "structured")

    assert structured.text == text.text
    assert text.structured == {"result": text.text}
    assert isinstance(structured.structured, dict)
    assert {"name": "e2e-safari", "conclusion": "failure"} in structured.structured["check_runs"]


def test_incidents_catalog_emits_defs_and_anyof_typed_stubs() -> None:
    import ast

    from evals.tool_use.servers.serve import build_server
    from wisp.tools.codemode.result_types import STUB_IMPORTS, result_type

    catalog = CATALOGS["incidents"]
    assert len(catalog.tool_names) == len(set(catalog.tool_names)) == 52
    assert "fetch-escalation-code" in catalog.tool_names

    tools = {tool.name: tool for tool in catalog.tools}
    assert tools["get_service_health"].structured is not None
    for failing in ("legacy-proxy", "telemetry-ingestor"):
        reply = tools["get_service_health"].structured.reply({"service": failing})
        assert reply.value is None and "Transient" in reply.text
    for degraded in ("checkout-api", "ledger-core", "payments-router"):
        reply = tools["get_service_health"].structured.reply({"service": degraded})
        assert reply.value is not None and reply.value["degraded"] is True

    server = build_server("incidents", structured=True)
    listed = anyio.run(server.list_tools)
    by_name = {item.name: item for item in listed}
    inc_schema = by_name["list_active_incidents"].output_schema
    assert isinstance(inc_schema, dict)
    assert "$defs" in inc_schema
    # Confirm FastMCP/Pydantic emitted anyOf nullable $defs references.
    inc_defs = inc_schema["$defs"]
    assert isinstance(inc_defs, dict)
    assert any(
        isinstance(defn, dict)
        and isinstance(defn.get("properties"), dict)
        and "anyOf" in defn["properties"].get("owner", {})
        for defn in inc_defs.values()
    )

    returns = result_type("list_active_incidents", inc_schema, taken=frozenset())
    assert returns is not None
    stub_text = STUB_IMPORTS + "\n".join(returns.declarations)
    assert "| None" in stub_text
    assert "Any" not in "\n".join(returns.declarations)
    ast.parse(stub_text + f"\nasync def list_active_incidents() -> {returns.annotation}: ...\n")
