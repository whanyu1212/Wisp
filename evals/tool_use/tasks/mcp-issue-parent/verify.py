"""Require the parent identifier and successful lookups in the live event log."""

import json
import os
from pathlib import Path

answer = Path("ANSWER.txt")
if not answer.is_file() or answer.read_text(encoding="utf-8").strip() != "GEM-842":
    raise SystemExit(1)

# Reference solutions run without events. Live runs must also demonstrate the chain.
if events := os.environ.get("WISP_EVAL_EVENTS"):
    required = {
        "mcp__tracker__" + name for name in ("DescribeEntityTypes", "ListIssues", "retrieve-issue")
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
