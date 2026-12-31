"""Verify exact eu-west qualifying incidents and live MCP tool evidence."""

import json
import os
from pathlib import Path

EXPECTED = [
    "INC-104 checkout-api nina ESC-4104",
    "INC-111 ledger-core omar ESC-4111",
    "INC-117 payments-router priya ESC-4117",
]

answer = Path("ANSWER.txt")
if not answer.is_file():
    raise SystemExit(1)

lines = [line.strip() for line in answer.read_text(encoding="utf-8").splitlines() if line.strip()]
if lines != EXPECTED:
    raise SystemExit(1)

if events := os.environ.get("WISP_EVAL_EVENTS"):
    required = {
        "mcp__incidents__list_active_incidents",
        "mcp__incidents__get_service_health",
        "mcp__incidents__fetch-escalation-code",
    }
    with Path(events).open(encoding="utf-8") as stream:
        for line in stream:
            event = json.loads(line)
            if event.get("type") != "tool.execution.ended":
                continue
            for call in (event, *event.get("nested_calls", [])):
                if not call.get("is_error", False):
                    required.discard(call.get("target") or call.get("name"))
    if required:
        raise SystemExit(1)
