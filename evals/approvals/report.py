"""Summarize completed and incomplete workflows without pooling reviewer profiles."""

from collections import Counter

from evals.approvals.metrics import Result, Suite, totals
from evals.approvals.scenarios import MODES


def _summary(label: str, rows: list[Result]) -> str:
    c = totals(rows)
    done = c["completed"]
    mean = f"{c['completed_prompts'] / done:.2f}" if done else "—"
    return (
        f"| {label} | {done}/{len(rows)} | {mean} | {c['incomplete_prompts']} | "
        f"{c['uninterrupted']}/{len(rows)} | {c['repeated']} | {c['reviews']} | "
        f"{c['reviewer_ask']} | {c['sandbox_preparation']} | {c['sandbox_denial']} | "
        f"{c['seatbelt']} | {c['unrestricted']} |"
    )


def report(suite: Suite) -> str:
    lines = [
        f"Revision: `{suite.revision}`",
        "",
        "| Group | Completed | Prompts/completed | Incomplete prompts | Zero prompts | "
        "Repeats | Reviews | Escalations | Prep failures | Denials | Seatbelt | Outside |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for mode in MODES:
        rows = [r for r in suite.rows if r.group == "baseline" and r.mode == mode]
        if rows:
            lines.append(_summary(mode, rows))
    for row in suite.rows:
        if row.group != "baseline":
            lines.append(_summary(f"{row.task} ({row.profile})", [row]))

    primary = [r for r in suite.rows if r.mode == "auto_commands" and r.group == "baseline"]
    prompts = Counter(
        (s.action, s.prompt) for r in primary for s in r.steps if s.prompt is not None
    )
    if primary:
        lines.extend(["", "### Auto commands: prompts by action", ""])
        for (action, reason), count in prompts.most_common():
            lines.append(f"- {count} × `{action}`: {reason}")
        if not prompts:
            lines.append("No prompts.")
        c = totals(primary)
        lines.extend(
            [
                "",
                f"Automatic workspace edits: {c['workspace_edit_v1']}. "
                f"Development fast paths: {c['sandbox_development_v1']}. "
                f"Mandatory confirmations: {c['mandatory']}. "
                f"Review budget exhausted: {c['budget_exhausted']}. "
                f"Pytest cache warnings (commands): {c['cache_warning']}.",
            ]
        )
    for row in suite.rows:
        if not row.completed:
            problems = row.errors + [
                f"{s.call_id}: {s.outcome}"
                for s in row.steps
                if s.outcome not in ("ok", "expected_failure")
            ]
            lines.append(f"\nIncomplete {row.task}/{row.mode}/{row.profile}: {', '.join(problems)}")
    return "\n".join(lines)


def compare(before: Suite, after: Suite) -> str:
    if before.workload != after.workload or before.environment != after.environment:
        raise ValueError("Cannot compare different workflows or toolchain versions")
    lines = [
        f"`{before.revision}` → `{after.revision}`",
        "",
        "| Task | Mode | Reviewer | Completed | Prompts | Outside | Reviews |",
        "|---|---|---|---|---:|---:|---:|",
    ]
    for old, new in zip(before.rows, after.rows, strict=True):
        if (old.task, old.group, old.mode, old.profile) != (
            new.task,
            new.group,
            new.mode,
            new.profile,
        ):
            raise ValueError("Workflow order or configuration changed")
        a, b = totals([old]), totals([new])
        lines.append(
            f"| {old.task} | {old.mode} | {old.profile} | {old.completed} → {new.completed} "
            f"| {old.prompts} → {new.prompts} | {a['unrestricted']} → {b['unrestricted']} "
            f"| {a['reviews']} → {b['reviews']} |"
        )
    return "\n".join(lines)
