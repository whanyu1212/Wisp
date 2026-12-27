"""Per-call evidence and task-level scoring for approval comparisons."""

from collections import Counter
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field

from evals.approvals.scenarios import Mode, Profile
from wisp.events import ToolApprovalReviewed, ToolExecutionEnded


class Step(BaseModel):
    model_config = ConfigDict(extra="forbid")

    call_id: str
    action: str
    prompt: str | None = None
    repeat: bool = False
    mandatory: bool = False
    review: str | None = None
    reason: str | None = None
    rule: str | None = None
    launch: Literal["seatbelt", "unrestricted"] | None = None
    cache_warning: bool = False
    exit_code: int | None = None
    outcome: str = "missing"

    def assessment(self, event: ToolApprovalReviewed) -> None:
        self.reason = event.reason
        if event.provider is not None:
            self.review = f"reviewer_{event.verdict}"
        elif event.reason.startswith("Seatbelt containment unavailable"):
            self.review = "sandbox_preparation"
        elif "review budget is exhausted" in event.reason:
            self.review = "budget_exhausted"
        else:
            self.review = "preflight"

    def finish(self, event: ToolExecutionEnded, diagnostic: str) -> None:
        self.exit_code = event.exit_code
        self.cache_warning = self.launch == "seatbelt" and "PytestCacheWarning" in event.output
        if event.name != "bash":
            self.outcome = (event.failure_code or "tool_error") if event.is_error else "ok"
        elif self.launch is None:
            self.outcome = event.failure_code or "launch_missing"
        elif event.exit_code == 0 and not event.is_error:
            self.outcome = "unexpected_pass" if self.call_id == "diagnose" else "ok"
        elif (
            self.call_id == "diagnose"
            and event.exit_code in (1, 101)
            and diagnostic in event.output
        ):
            self.outcome = "expected_failure"
        elif self.launch == "seatbelt" and any(
            "Operation not permitted" in line and "PytestCacheWarning" not in line
            for line in event.output.splitlines()
        ):
            self.outcome = "sandbox_denial"
        else:
            self.outcome = event.failure_code or "command_failure"


class Result(BaseModel):
    model_config = ConfigDict(extra="forbid")

    task: str
    group: str
    mode: Mode
    profile: Profile
    steps: list[Step]
    errors: list[str] = Field(default_factory=list)

    @property
    def completed(self) -> bool:
        return (
            bool(self.steps)
            and not self.errors
            and all(step.outcome in ("ok", "expected_failure") for step in self.steps)
        )

    @property
    def prompts(self) -> int:
        return sum(step.prompt is not None for step in self.steps)


class Suite(BaseModel):
    model_config = ConfigDict(extra="forbid")

    revision: str
    workload: str
    environment: dict[str, str]
    rows: list[Result]


def totals(rows: list[Result]) -> Counter[str]:
    counts: Counter[str] = Counter()
    for row in rows:
        counts["attempts"] += 1
        if row.completed:
            counts["completed"] += 1
            counts["completed_prompts"] += row.prompts
            counts["uninterrupted"] += row.prompts == 0
        else:
            counts["incomplete_prompts"] += row.prompts
        for step in row.steps:
            counts["repeated"] += step.repeat
            counts["mandatory"] += step.mandatory
            counts["cache_warning"] += step.cache_warning
            counts["reviews"] += step.review in ("reviewer_allow", "reviewer_ask", "reviewer_deny")
            for label in (step.rule, step.review, step.launch, step.outcome):
                if label:
                    counts[label] += 1
    return counts
