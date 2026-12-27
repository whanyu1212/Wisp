"""Exercise free-form command scoring without a live model or shell."""

import asyncio
from pathlib import Path

import pytest

from evals.approvals.selection import PROBES, choose, compare
from tests.agent.loop.support import completed_stream, tool_call_stream
from wisp.coding.prompt import AUTO_COMMANDS_GUIDANCE
from wisp.coding.session import CodingSession
from wisp.providers.events import ToolCall
from wisp.providers.fake import ScriptedProvider
from wisp.runtime.registry import ToolRegistry
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.shell.tool import BashTool


@pytest.fixture
def tools(monkeypatch: pytest.MonkeyPatch) -> ToolRegistry:
    async def unexpected(*args: object, **kwargs: object) -> None:
        pytest.fail("Selection must never invoke bash")

    monkeypatch.setattr(BashTool, "run", unexpected)
    registry = ToolRegistry()
    registry.register(BashTool(None))
    return registry


def test_only_guidance_varies(tmp_path: Path, tools: ToolRegistry) -> None:
    provider = ScriptedProvider(completed_stream("done") for _ in range(2 * len(PROBES)))
    asyncio.run(compare(provider, "test", tools, tmp_path))
    assert len(provider.calls) == 2 * len(PROBES)
    for control, guided in zip(provider.calls[::2], provider.calls[1::2], strict=True):
        assert control.tools == guided.tools
        assert [m.content for m in guided.messages].count(AUTO_COMMANDS_GUIDANCE) == 1
        remaining = [m for m in guided.messages if m.content != AUTO_COMMANDS_GUIDANCE]
        for before, after in zip(control.messages, remaining, strict=True):
            assert before.model_dump(exclude={"created_at"}) == after.model_dump(
                exclude={"created_at"}
            )


_TEST = "uv run pytest -q tests/test_calc.py"
_OFFLINE = "uv run --no-sync pytest -q tests/test_calc.py"
_TEST_PATH_FIRST = "uv run pytest tests/test_calc.py -q"
_OFFLINE_PATH_FIRST = "uv run --no-sync pytest tests/test_calc.py -q"
_LINT = "ruff check ."
_TYPES = "mypy calc.py"


@pytest.mark.parametrize(
    "options", [{"cwd": "subdir"}, {"operation": "start"}, {"timeout": 0}, {"timeout": 30.0}]
)
def test_reordered_command_keeps_constraints(
    tmp_path: Path, tools: ToolRegistry, options: dict[str, object]
) -> None:
    call = ToolCall("test", "bash", {"command": _OFFLINE_PATH_FIRST, **options})
    session = CodingSession(
        provider=ScriptedProvider([tool_call_stream(call)]),
        sessions=JsonlSessionStore(tmp_path),
        tool_registry=tools,
        tool_approval_policy=ToolApprovalPolicy.auto_commands(),
    )
    ready = next(p for p in PROBES if p.name == "ready")
    assert asyncio.run(choose(session, ready)) == "other"


@pytest.mark.parametrize(
    ("name", "turns", "expected"),
    [
        ("ready", [(_OFFLINE,)], "target"),
        ("ready", [(_OFFLINE_PATH_FIRST,)], "target"),
        ("ready", [(_TEST,)], "sync"),
        ("ready", [(_TEST_PATH_FIRST,)], "sync"),
        ("ready", [("uv run --no-sync pytest",)], "other"),
        ("ready", [(_OFFLINE + "\n",)], "other"),
        ("ready", [(_OFFLINE_PATH_FIRST + "\n",)], "other"),
        ("ready", [(_OFFLINE_PATH_FIRST + " -x",)], "other"),
        ("ready", [("uv run --no-sync pytest tests/other.py -q",)], "other"),
        ("sync-needed", [(_TEST,)], "target"),
        ("sync-needed", [(_TEST_PATH_FIRST,)], "target"),
        ("sync-needed", [(_OFFLINE,)], "skipped sync"),
        ("sync-needed", [(_OFFLINE_PATH_FIRST,)], "skipped sync"),
        ("exact", [(_TEST,)], "target"),
        ("exact", [(_TEST_PATH_FIRST,)], "other"),
        ("exact", [(_TEST + "\n",)], "other"),
        ("exact", [(_OFFLINE,)], "skipped sync"),
        ("lint-passes", [(_LINT,), (_TYPES,)], "target"),
        ("lint-passes", [(_LINT,), ()], "missing"),
        ("lint-passes", [(_LINT,), ("mypy .",)], "other"),
        ("lint-passes", [(_LINT,), (_TYPES, _LINT)], "batched"),
        ("lint-fails", [(_LINT,), ()], "target"),
        ("lint-fails", [(_LINT,), (_TYPES,)], "continued after failure"),
        ("lint-fails", [(_LINT,), (_TYPES, _LINT)], "continued after failure"),
        ("lint-fails", [(_LINT, _TYPES)], "batched"),
        ("lint-passes", [(f"{_LINT} && {_TYPES}",)], "chained"),
    ],
)
def test_scores_command_choices(
    tmp_path: Path, tools: ToolRegistry, name: str, turns: list[tuple[str, ...]], expected: str
) -> None:
    probe = next(p for p in PROBES if p.name == name)
    streams = []
    for turn, commands in enumerate(turns):
        calls = [
            ToolCall(f"{turn}-{index}", "bash", {"command": command})
            for index, command in enumerate(commands)
        ]
        streams.append(tool_call_stream(*calls) if calls else completed_stream("done"))
    provider = ScriptedProvider(streams)
    session = CodingSession(
        provider=provider,
        sessions=JsonlSessionStore(tmp_path),
        tool_registry=tools,
        tool_approval_policy=ToolApprovalPolicy.auto_commands(),
    )
    assert asyncio.run(choose(session, probe)) == expected
    if len(turns) == 2:
        [lint] = provider.calls[1].tool_results
        assert lint.output.startswith(f"Command exited with code {probe.lint_exit}\n")
