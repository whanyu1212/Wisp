"""Run one serialized, offline coding session per temporary project."""

import asyncio
import json
import os
import tempfile
from collections.abc import AsyncIterator, Mapping, Sequence
from copy import deepcopy
from pathlib import Path

from evals.approvals.metrics import Result, Step
from evals.approvals.scenarios import Case, Profile
from wisp.agent.loop.stream_cleanup import closing_stream
from wisp.coding.session import CodingSession
from wisp.config.runtime import WispConfig
from wisp.events import (
    AgentCompleted,
    ToolApprovalRequested,
    ToolApprovalResolved,
    ToolApprovalReviewed,
    ToolExecutionEnded,
)
from wisp.messages import Message
from wisp.providers.base import ToolCallResult, ToolSpec
from wisp.providers.events import (
    ProviderEvent,
    ProviderResponseCompleted,
    ProviderResponseStarted,
    ProviderToolCallCompleted,
    ToolCall,
)
from wisp.rpc.host import RpcToolApprovalPolicy
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.context import ToolContext
from wisp.tools.files.operations import EditTool, ReadTool
from wisp.tools.policy import ToolPolicy
from wisp.tools.shell.seatbelt import active_seatbelt
from wisp.tools.shell.supervisor import ProcessSupervisor
from wisp.tools.shell.tool import BashTool


class WorkflowProvider:
    """Keep reviewer requests independent of the next scripted coding turn."""

    name = "scripted"
    default_model: str | None = "offline"

    def __init__(self, calls: list[ToolCall], profile: Profile) -> None:
        self.calls = iter(calls)
        self.current: ToolCall | None = None
        self.profile = profile

    async def stream(
        self,
        messages: Sequence[Message],
        *,
        model: str | None = None,
        tools: Sequence[ToolSpec] = (),
        tool_results: Sequence[ToolCallResult] = (),
        previous_response_id: str | None = None,
        effort: str | None = None,
    ) -> AsyncIterator[ProviderEvent]:
        yield ProviderResponseStarted(model="offline")
        if not tools:
            if self.profile == "unavailable":
                raise RuntimeError("Simulated reviewer outage")
            verdict = "allow" if self.profile == "permissive" else "ask"
            yield ProviderResponseCompleted(
                content=json.dumps(
                    {"verdict": verdict, "reason": f"Scripted {self.profile} review"}
                )
            )
            return
        self.current = next(self.calls, None)
        if self.current is None:
            yield ProviderResponseCompleted(content="Done")
            return
        # Keep the authority for a one-time approval separate from runtime arguments.
        call = deepcopy(self.current)
        yield ProviderToolCallCompleted(tool_call=call)
        yield ProviderResponseCompleted(content="", tool_calls=(call,), finish_reason="tool_calls")


def fixture_environment(home: Path) -> dict[str, str]:
    return {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "TMPDIR": str(home),
        "LANG": "en_US.UTF-8",
        "RUSTUP_HOME": str(Path.home() / ".rustup"),
        "RUSTUP_AUTO_INSTALL": "0",
        "CARGO_NET_OFFLINE": "true",
        "UV_OFFLINE": "1",
        "npm_config_offline": "true",
        "PYTHONDONTWRITEBYTECODE": "1",
    }


class FixtureSupervisor(ProcessSupervisor):
    """Observe actual launches and block any unplanned or unrestricted fallback."""

    def __init__(self, repo: Path, provider: WorkflowProvider, steps: dict[str, Step]) -> None:
        super().__init__(max_processes=1)
        self.repo = repo
        self.provider = provider
        self.steps = steps
        self.approved: str | None = None
        self.blocked = False

    async def _spawn(
        self, command: str, *, cwd: Path, env: Mapping[str, str] | None
    ) -> asyncio.subprocess.Process:
        current = self.provider.current
        sandbox = active_seatbelt()
        if (
            current is None
            or current.name != "bash"
            or cwd != self.repo
            or command != current.arguments["command"]
            or self.steps[current.call_id].launch is not None
            or (sandbox is None and self.approved != current.call_id)
        ):
            self.blocked = True
            raise RuntimeError("Unexpected fixture launch or missing one-time approval")
        self.approved = None
        # Seatbelt supplies its own isolated environment. The one-time approval arm
        # also needs a private HOME and must never inherit credentials or build flags.
        home = self.repo.parent / "home"
        process = await super()._spawn(command, cwd=cwd, env=fixture_environment(home))
        self.steps[current.call_id].launch = "seatbelt" if sandbox else "unrestricted"
        return process


def matches_request(request: ToolApprovalRequested, call: ToolCall | None) -> bool:
    return (
        call is not None
        and call.name in ("edit", "bash")
        and request.call_id == call.call_id
        and request.name == call.name
        and request.target is None
        and request.arguments == call.arguments
        and request.grants_allowed
        and request.outside_sandbox == (call.name == "bash")
    )


def _answer(
    request: ToolApprovalRequested,
    policy: RpcToolApprovalPolicy,
    supervisor: FixtureSupervisor,
    prompted: set[str],
    result: Result,
) -> None:
    step = supervisor.steps[request.call_id]
    key = json.dumps([request.name, request.arguments], sort_keys=True)
    step.repeat = key in prompted
    prompted.add(key)
    step.prompt = request.prompt_reason or "unknown"
    step.mandatory = not request.grants_allowed
    allowed = (
        matches_request(request, supervisor.provider.current)
        and step.review != "sandbox_preparation"
    )
    if not policy.resolve_approval(call_id=request.call_id, approved=allowed):
        raise RuntimeError("Stale approval request")
    if allowed and request.name == "bash":
        supervisor.approved = request.call_id
    if not allowed:
        result.errors.append(f"{request.call_id}: refused unexpected approval")


async def run_case(case: Case) -> Result:
    with tempfile.TemporaryDirectory(prefix="wisp-approvals-") as directory:
        root = Path(directory).resolve()
        repo = root / "project"
        (root / "home").mkdir()
        for name, text in {**case.task.files, case.task.path: case.task.broken}.items():
            path = repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        result = await _run_session(case, repo)
        for name, text in case.task.expected_files().items():
            path = repo / name
            if not path.is_file() or path.read_bytes() != text.encode():
                result.errors.append(f"unexpected final contents: {name}")
        return result


async def _run_session(case: Case, repo: Path) -> Result:
    calls = case.task.calls()
    steps = {
        call.call_id: Step(
            call_id=call.call_id,
            action=str(call.arguments.get("command") or f"{call.name} {case.task.path}"),
        )
        for call in calls
    }
    result = Result(
        task=case.task.key,
        group=case.group,
        mode=case.mode,
        profile=case.profile,
        steps=list(steps.values()),
    )
    provider = WorkflowProvider(calls, case.profile)
    supervisor = FixtureSupervisor(repo, provider, steps)
    bash = BashTool(supervisor)
    registry = ToolRegistry()
    registry.register(ReadTool())
    registry.register(EditTool())
    registry.register(bash)
    fallback = {
        "ask": ToolApprovalPolicy.require_approval,
        "auto": ToolApprovalPolicy.auto_edits,
        "auto_commands": ToolApprovalPolicy.auto_commands,
    }[case.mode]()
    # No project path: RPC never loads the developer's saved mode or prefix grants.
    policy = RpcToolApprovalPolicy(fallback)
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(repo.parent / "sessions"),
        tool_registry=registry,
        tool_context=ToolContext.from_config(WispConfig(), cwd=repo, workspace_root=repo),
        tool_policy=ToolPolicy.allow_all_tools(),
        tool_approval_policy=policy,
        max_tool_iterations=len(calls) + 1,
    )
    prompted: set[str] = set()
    completed = False
    prompt = f"Fix {case.task.path} and verify with {case.task.check}."
    try:
        async with asyncio.timeout(180), closing_stream(session.run(prompt)) as events:
            async for event in events:
                if isinstance(event, ToolApprovalRequested):
                    _answer(event, policy, supervisor, prompted, result)
                elif isinstance(event, ToolApprovalReviewed):
                    steps[event.call_id].assessment(event)
                elif isinstance(event, ToolApprovalResolved):
                    steps[event.call_id].rule = event.rule_id
                elif isinstance(event, ToolExecutionEnded):
                    steps[event.call_id].finish(event, case.task.diagnostic)
                elif isinstance(event, AgentCompleted):
                    completed = event.outcome == "completed"
    except TimeoutError:
        result.errors.append("workflow timeout")
    finally:
        await bash.aclose()
    if supervisor.blocked:
        raise RuntimeError(f"{case.task.key}: unsafe launch blocked")
    if not completed:
        result.errors.append("session did not complete")
    return result
