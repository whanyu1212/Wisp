"""Synthetic 52-tool incidents catalog with $defs, anyOf nullables, partial failures, and proxy."""

from __future__ import annotations

import json

from typing_extensions import TypedDict

from evals.tool_use.servers.model import (
    Arguments,
    Catalog,
    CatalogTool,
    Parameter,
    Reply,
    structured_tool,
)


class _Owner(TypedDict):
    handle: str
    team: str


class _Runbook(TypedDict):
    slug: str
    tier: int


class _Incident(TypedDict):
    incident_id: str
    service: str
    region: str
    severity: str
    owner: _Owner | None
    runbook: _Runbook | None


class _IncidentList(TypedDict):
    incidents: list[_Incident]


class _Dependency(TypedDict):
    name: str
    healthy: bool


class _ServiceHealth(TypedDict):
    service: str
    degraded: bool
    error_rate_pct: float
    dependency: _Dependency | None


class _Regions(TypedDict):
    regions: list[str]


_INCIDENTS: tuple[_Incident, ...] = (
    # eu-west decoys: missing owner or runbook
    {
        "incident_id": "INC-101",
        "service": "auth-edge",
        "region": "eu-west",
        "severity": "sev1",
        "owner": None,
        "runbook": {"slug": "rb-auth-edge", "tier": 1},
    },
    # eu-west sev1 candidate whose health probe fails transiently
    {
        "incident_id": "INC-102",
        "service": "legacy-proxy",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "devon", "team": "edge"},
        "runbook": {"slug": "rb-legacy-proxy", "tier": 1},
    },
    # us-east decoy: meets all criteria except region
    {
        "incident_id": "INC-103",
        "service": "us-checkout",
        "region": "us-east",
        "severity": "sev1",
        "owner": {"handle": "alex", "team": "commerce"},
        "runbook": {"slug": "rb-us-checkout", "tier": 1},
    },
    # Qualifying eu-west #1
    {
        "incident_id": "INC-104",
        "service": "checkout-api",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "nina", "team": "commerce"},
        "runbook": {"slug": "rb-checkout-api", "tier": 1},
    },
    # eu-west decoy: missing runbook
    {
        "incident_id": "INC-105",
        "service": "cart-cache",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "eli", "team": "commerce"},
        "runbook": None,
    },
    # eu-west decoy: sev2
    {
        "incident_id": "INC-106",
        "service": "invoice-worker",
        "region": "eu-west",
        "severity": "sev2",
        "owner": {"handle": "maya", "team": "billing"},
        "runbook": {"slug": "rb-invoice-worker", "tier": 2},
    },
    # us-east decoy
    {
        "incident_id": "INC-107",
        "service": "us-ledger",
        "region": "us-east",
        "severity": "sev1",
        "owner": {"handle": "sam", "team": "core"},
        "runbook": {"slug": "rb-us-ledger", "tier": 1},
    },
    # eu-west sev1 candidate that is NOT degraded
    {
        "incident_id": "INC-108",
        "service": "search-index",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "kai", "team": "search"},
        "runbook": {"slug": "rb-search-index", "tier": 1},
    },
    # eu-west decoy: sev2
    {
        "incident_id": "INC-109",
        "service": "email-relay",
        "region": "eu-west",
        "severity": "sev2",
        "owner": {"handle": "jules", "team": "comms"},
        "runbook": {"slug": "rb-email-relay", "tier": 2},
    },
    # us-east decoy
    {
        "incident_id": "INC-110",
        "service": "us-payments",
        "region": "us-east",
        "severity": "sev2",
        "owner": {"handle": "pat", "team": "payments"},
        "runbook": None,
    },
    # Qualifying eu-west #2
    {
        "incident_id": "INC-111",
        "service": "ledger-core",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "omar", "team": "core"},
        "runbook": {"slug": "rb-ledger-core", "tier": 1},
    },
    # eu-west decoy: sev3
    {
        "incident_id": "INC-112",
        "service": "metrics-rollup",
        "region": "eu-west",
        "severity": "sev3",
        "owner": {"handle": "tessa", "team": "obs"},
        "runbook": {"slug": "rb-metrics-rollup", "tier": 3},
    },
    # us-east decoy
    {
        "incident_id": "INC-113",
        "service": "us-search",
        "region": "us-east",
        "severity": "sev1",
        "owner": None,
        "runbook": {"slug": "rb-us-search", "tier": 1},
    },
    # eu-west decoy: sev3
    {
        "incident_id": "INC-114",
        "service": "audit-sink",
        "region": "eu-west",
        "severity": "sev3",
        "owner": {"handle": "liam", "team": "security"},
        "runbook": {"slug": "rb-audit-sink", "tier": 3},
    },
    # eu-west sev1 candidate whose health probe fails transiently
    {
        "incident_id": "INC-115",
        "service": "telemetry-ingestor",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "sara", "team": "obs"},
        "runbook": {"slug": "rb-telemetry", "tier": 1},
    },
    # us-east decoy
    {
        "incident_id": "INC-116",
        "service": "us-gateway",
        "region": "us-east",
        "severity": "sev1",
        "owner": {"handle": "lee", "team": "edge"},
        "runbook": {"slug": "rb-us-gateway", "tier": 1},
    },
    # Qualifying eu-west #3
    {
        "incident_id": "INC-117",
        "service": "payments-router",
        "region": "eu-west",
        "severity": "sev1",
        "owner": {"handle": "priya", "team": "payments"},
        "runbook": {"slug": "rb-payments-router", "tier": 1},
    },
    # us-east decoy
    {
        "incident_id": "INC-118",
        "service": "us-billing",
        "region": "us-east",
        "severity": "sev3",
        "owner": {"handle": "dana", "team": "billing"},
        "runbook": {"slug": "rb-us-billing", "tier": 3},
    },
)

_HEALTH: dict[str, _ServiceHealth | None] = {
    "auth-edge": {
        "service": "auth-edge",
        "degraded": True,
        "error_rate_pct": 9.5,
        "dependency": {"name": "redis-eu", "healthy": False},
    },
    "legacy-proxy": None,
    "us-checkout": {
        "service": "us-checkout",
        "degraded": True,
        "error_rate_pct": 12.1,
        "dependency": {"name": "db-us", "healthy": False},
    },
    "checkout-api": {
        "service": "checkout-api",
        "degraded": True,
        "error_rate_pct": 14.2,
        "dependency": {"name": "payments-db-eu", "healthy": False},
    },
    "cart-cache": {
        "service": "cart-cache",
        "degraded": True,
        "error_rate_pct": 6.4,
        "dependency": None,
    },
    "invoice-worker": {
        "service": "invoice-worker",
        "degraded": True,
        "error_rate_pct": 4.0,
        "dependency": None,
    },
    "us-ledger": {
        "service": "us-ledger",
        "degraded": True,
        "error_rate_pct": 11.0,
        "dependency": {"name": "ledger-db-us", "healthy": False},
    },
    "search-index": {
        "service": "search-index",
        "degraded": False,
        "error_rate_pct": 0.2,
        "dependency": {"name": "elastic-eu", "healthy": True},
    },
    "email-relay": {
        "service": "email-relay",
        "degraded": False,
        "error_rate_pct": 0.1,
        "dependency": None,
    },
    "us-payments": {
        "service": "us-payments",
        "degraded": False,
        "error_rate_pct": 0.0,
        "dependency": None,
    },
    "ledger-core": {
        "service": "ledger-core",
        "degraded": True,
        "error_rate_pct": 18.7,
        "dependency": {"name": "pg-primary-eu", "healthy": False},
    },
    "metrics-rollup": {
        "service": "metrics-rollup",
        "degraded": False,
        "error_rate_pct": 0.3,
        "dependency": None,
    },
    "us-search": {
        "service": "us-search",
        "degraded": True,
        "error_rate_pct": 7.1,
        "dependency": None,
    },
    "audit-sink": {
        "service": "audit-sink",
        "degraded": False,
        "error_rate_pct": 0.0,
        "dependency": None,
    },
    "telemetry-ingestor": None,
    "us-gateway": {
        "service": "us-gateway",
        "degraded": True,
        "error_rate_pct": 8.8,
        "dependency": {"name": "edge-us", "healthy": False},
    },
    "payments-router": {
        "service": "payments-router",
        "degraded": True,
        "error_rate_pct": 21.4,
        "dependency": {"name": "stripe-gateway", "healthy": False},
    },
    "us-billing": {
        "service": "us-billing",
        "degraded": False,
        "error_rate_pct": 0.0,
        "dependency": None,
    },
}

_ESCALATION_CODES: dict[tuple[str, str], str] = {
    ("INC-104", "nina"): "ESC-4104",
    ("INC-111", "omar"): "ESC-4111",
    ("INC-117", "priya"): "ESC-4117",
    ("INC-103", "alex"): "ESC-4103",
    ("INC-107", "sam"): "ESC-4107",
    ("INC-108", "kai"): "ESC-4108",
    ("INC-116", "lee"): "ESC-4116",
}


def _list_active_incidents(arguments: Arguments) -> Reply:
    region = arguments.get("region")
    if region is not None and region not in ("eu-west", "us-east"):
        return Reply(f"Unknown region: {region}", None)
    rows = [row for row in _INCIDENTS if region is None or row["region"] == region]
    value: _IncidentList = {"incidents": rows}
    return Reply(json.dumps(value), value)


def _get_service_health(arguments: Arguments) -> Reply:
    service = str(arguments.get("service", ""))
    if service not in _HEALTH:
        return Reply(f"Unknown service: {service}", None)
    health = _HEALTH[service]
    if health is None:
        return Reply(
            f"Transient telemetry error: health probe timed out for {service}",
            None,
        )
    return Reply(json.dumps(health), health)


def _fetch_escalation_code(arguments: Arguments) -> str:
    incident_id = str(arguments.get("incident_id", "")).strip()
    owner_handle = str(arguments.get("owner_handle", "")).strip().lstrip("@")
    code = _ESCALATION_CODES.get((incident_id, owner_handle))
    if code is None:
        return f"No escalation code found for {incident_id} / {owner_handle}"
    return f"Escalation code for {incident_id} (owner @{owner_handle}): {code}"


def _list_regions(_arguments: Arguments) -> Reply:
    value: _Regions = {"regions": ["eu-west", "us-east"]}
    return Reply(json.dumps(value), value)


_DECOY_DOMAINS: tuple[tuple[str, str], ...] = (
    ("alerts", "alerting rules and silenced windows"),
    ("postmortems", "published incident postmortem documents"),
    ("oncall_rotations", "on-call shift rosters"),
    ("maintenance_windows", "planned maintenance windows"),
    ("sla_reports", "monthly SLA attainment summaries"),
    ("capacity_plans", "cluster capacity forecasts"),
    ("deploy_freezes", "active deployment freeze schedules"),
    ("change_tickets", "production change approval tickets"),
    ("pager_policies", "notification channel routing policies"),
    ("status_pages", "public status page components"),
    ("synthetic_probes", "external uptime probe configurations"),
    ("error_budgets", "quarterly SLO error budget burn rates"),
)

_DECOY_VERBS: tuple[tuple[str, str], ...] = (
    ("list", "List"),
    ("get", "Get one entry from"),
    ("summarize", "Summarize recent activity for"),
    ("audit", "Inspect audit history for"),
)


def _decoy_tools() -> tuple[CatalogTool, ...]:
    tools: list[CatalogTool] = []
    for domain, desc in _DECOY_DOMAINS:
        for verb, verb_label in _DECOY_VERBS:
            name = f"{verb}_{domain}"

            def respond(arguments: Arguments, *, tool_name: str = name) -> str:
                return f"{tool_name}: no matching records for {dict(arguments)}"

            tools.append(
                CatalogTool(
                    name=name,
                    description=f"{verb_label} {desc}.",
                    respond=respond,
                    parameters=(
                        Parameter("scope", "string", "Optional filter scope.", required=False),
                    ),
                )
            )
    return tuple(tools)


INCIDENTS = Catalog(
    reject_text_errors=True,
    parameters=(),
    tools=(
        *_decoy_tools(),
        structured_tool(
            "list_regions",
            "List deployment regions tracked by the incidents service.",
            _list_regions,
            _Regions,
            (),
        ),
        structured_tool(
            "list_active_incidents",
            "List active production incidents with nested owner and runbook details.",
            _list_active_incidents,
            _IncidentList,
            (
                Parameter(
                    "region",
                    "string",
                    "Optional region filter such as eu-west or us-east.",
                    required=False,
                ),
            ),
        ),
        structured_tool(
            "get_service_health",
            "Check live health and degraded status for one service name. "
            "May fail transiently on unreachable probes.",
            _get_service_health,
            _ServiceHealth,
            (Parameter("service", "string", "Exact service name from an incident."),),
        ),
        CatalogTool(
            name="fetch-escalation-code",
            description=(
                "Fetch the escalation code text for one incident_id and owner_handle. "
                "Call via mcp_call because its name contains hyphens."
            ),
            respond=_fetch_escalation_code,
            parameters=(
                Parameter("incident_id", "string", "Incident ID such as INC-104."),
                Parameter("owner_handle", "string", "Owner handle without leading @."),
            ),
        ),
    ),
)
