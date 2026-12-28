"""One-shot naming across the live command queue and saved session catalog."""

from __future__ import annotations

import json
from collections.abc import AsyncIterator, Sequence
from contextlib import asynccontextmanager
from pathlib import Path

import anyio
import pytest

from tests.cli.rpc_mode_support import runtime_with_provider
from tests.support.rpc import InProcessRpcHost
from wisp.config.runtime import WispConfig
from wisp.events import (
    RpcCommandFinished,
    RpcMessagesReported,
    RpcSessionsReported,
    RpcSessionTitleGenerated,
)
from wisp.messages import Message
from wisp.providers.base import ToolCallResult, ToolSpec
from wisp.providers.events import (
    ProviderEvent,
    ProviderResponseCompleted,
    ProviderResponseFailed,
    ProviderResponseStarted,
)
from wisp.providers.fake import ProviderRequest
from wisp.rpc.commands import (
    CancelCommand,
    FollowUpCommand,
    GetMessagesCommand,
    GetSessionsCommand,
    NewSessionCommand,
    PromptCommand,
    RpcCommand,
    SetSessionNameCommand,
)
from wisp.rpc.host import InProcessOptions


class TitleProvider:
    name = "openai-codex"
    default_model = "gpt-6-sol"

    def __init__(self, title: str = "Fix retry timeouts") -> None:
        self.title = title
        self.calls: list[ProviderRequest] = []
        self.started = anyio.Event()
        self.release = anyio.Event()
        self.closed = anyio.Event()
        self.prompt_started = anyio.Event()
        self.continue_prompt = anyio.Event()
        self.truncated = False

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
        self.calls.append(
            ProviderRequest(
                tuple(messages),
                model,
                tuple(tools),
                tuple(tool_results),
                previous_response_id,
                effort=effort,
            )
        )
        yield ProviderResponseStarted(model=model or self.default_model)
        if model == "gpt-6-luna":
            self.started.set()
            try:
                await self.release.wait()
                if not self.title:
                    raise RuntimeError("title request failed")
                yield ProviderResponseCompleted(content=self.title)
            finally:
                self.closed.set()
        elif messages[-1].content == "Fail":
            yield ProviderResponseFailed(message="provider unavailable")
        else:
            if messages[-1].content == "Wait":
                self.prompt_started.set()
                await self.continue_prompt.wait()
            answer = "Other task" if messages[-1].content == "Next" else "Fixed the timeout."
            yield ProviderResponseCompleted(
                content=answer,
                finish_reason="length" if self.truncated and len(self.calls) == 1 else "stop",
            )


@asynccontextmanager
async def _host(
    root: Path, provider: TitleProvider, *, enabled: bool = True, resume: str | None = None
) -> AsyncIterator[InProcessRpcHost]:
    harness = await InProcessRpcHost.start(
        WispConfig(
            provider=provider.name,
            model=provider.default_model,
            session_dir=root / "sessions",
            auto_session_title=enabled,
        ),
        options=InProcessOptions(
            startup_trusted=True, project_context_root=root, cwd=root, resume=resume
        ),
        runtime=await runtime_with_provider(provider),
    )
    try:
        with anyio.fail_after(8):
            yield harness
    finally:
        await harness.close()


async def _run(host: InProcessRpcHost, command: RpcCommand) -> list[object]:
    await host.send(command)
    events: list[object] = []
    async for event in host.events():
        events.append(event)
        if isinstance(event, RpcCommandFinished) and event.command_id == command.id:
            assert event.ok, event.error
            return events
    raise AssertionError("host stopped before completion")


def test_first_exchange_titles_once(tmp_path: Path) -> None:
    async def scenario() -> None:
        provider = TitleProvider()
        async with _host(tmp_path, provider) as host:
            await _run(host, PromptCommand(id="first", prompt="Fix retries"))
            await provider.started.wait()
            request = provider.calls[1]
            assert request.model == "gpt-6-luna"
            assert request.effort == "low"
            assert (
                not request.tools
                and not request.tool_results
                and request.previous_response_id is None
            )
            assert [m.role for m in request.messages] == ["system", "user"]
            assert json.loads(request.messages[1].content) == {
                "request": "Fix retries",
                "reply": "Fixed the timeout.",
            }
            # The user can keep working while the title request waits.
            await _run(host, PromptCommand(id="second", prompt="Check logs"))
            provider.release.set()
            event = await anext(host.events())
            assert isinstance(event, RpcSessionTitleGenerated)
            assert event.name == provider.title
            events = await _run(host, GetSessionsCommand(id="list"))
            catalog = next(e for e in events if isinstance(e, RpcSessionsReported))
            assert catalog.selected_session_name == catalog.sessions[0].name == provider.title
            assert catalog.sessions[0].session_id == event.session_id
            assert [c.model for c in provider.calls] == ["gpt-6-sol", "gpt-6-luna", "gpt-6-sol"]
            assert provider.title not in str(host.host.coordinator.session_state.history)
        async with _host(tmp_path, provider, resume=event.session_id) as resumed:
            reports = await _run(resumed, GetMessagesCommand(id="startup"))
            page = next(e for e in reports if isinstance(e, RpcMessagesReported))
            assert page.session_name == provider.title

    anyio.run(scenario)


@pytest.mark.parametrize(
    ("second", "truncated"), [("Next", False), ("Fail", False), ("Next", True)]
)
def test_followup_keeps_first_reply(tmp_path: Path, second: str, truncated: bool) -> None:
    async def scenario() -> None:
        provider = TitleProvider()
        provider.truncated = truncated
        async with _host(tmp_path, provider) as host:
            await host.send(PromptCommand(id="first", prompt="Wait"))
            await provider.prompt_started.wait()
            await _run(host, FollowUpCommand(id="queued", content=second))
            provider.continue_prompt.set()
            await provider.started.wait()
            assert provider.calls[1].messages[-1].content == second
            assert json.loads(provider.calls[2].messages[-1].content) == {
                "request": "Wait",
                "reply": "Fixed the timeout.",
            }
            provider.release.set()

    anyio.run(scenario)


@pytest.mark.parametrize("first", ["Fail", "Wait"])
def test_unsuccessful_prompt_preserves_eligibility(tmp_path: Path, first: str) -> None:
    async def scenario() -> None:
        provider = TitleProvider()
        async with _host(tmp_path, provider) as host:
            other = host.host.sessions.create()
            await other.append_message(Message(role="user", content="Older task"))
            await host.send(PromptCommand(id="first", prompt=first))
            if first == "Wait":
                await provider.prompt_started.wait()
                await host.send(CancelCommand(id="cancel", target_id="first"))
            async for event in host.events():
                if isinstance(event, RpcCommandFinished) and event.command_id == "first":
                    break
            await _run(
                host,
                SetSessionNameCommand(id="rename", session_id=other.session_id, name="Custom"),
            )
            await _run(host, PromptCommand(id="second", prompt="Fix retries"))
            await provider.started.wait()
            assert json.loads(provider.calls[-1].messages[-1].content)["request"] == "Fix retries"
            assert [call.model for call in provider.calls].count("gpt-6-luna") == 1
            provider.release.set()

    anyio.run(scenario)


@pytest.mark.parametrize("name", ["Custom", ""])
def test_manual_choice_beats_title(tmp_path: Path, name: str) -> None:
    async def scenario() -> None:
        provider = TitleProvider()
        async with _host(tmp_path, provider) as host:
            await _run(host, PromptCommand(id="first", prompt="Fix retries"))
            await provider.started.wait()
            await _run(host, SetSessionNameCommand(id="manual", name=name))
            provider.release.set()
            await provider.closed.wait()
            events = await _run(host, GetSessionsCommand(id="list"))
            assert not any(isinstance(e, RpcSessionTitleGenerated) for e in events)
            catalog = next(e for e in events if isinstance(e, RpcSessionsReported))
            assert catalog.sessions[0].name == catalog.selected_session_name == (name or None)

    anyio.run(scenario)


@pytest.mark.parametrize("title", ["", "Bad\nTitle", "\x1b]52;bad", "界" * 100])
def test_invalid_titles_never_retry(tmp_path: Path, title: str) -> None:
    async def scenario() -> None:
        provider = TitleProvider(title)
        provider.release.set()
        async with _host(tmp_path, provider) as host:
            await _run(host, PromptCommand(id="first", prompt="Fix retries"))
            await provider.closed.wait()
            await _run(host, PromptCommand(id="second", prompt="Check logs"))
            session = host.host.sessions.latest()
            assert session.read_name() is None
        async with _host(tmp_path, provider, resume=session.session_id) as resumed:
            await _run(resumed, PromptCommand(id="third", prompt="Continue"))
        assert [call.model for call in provider.calls].count("gpt-6-luna") == 1

    anyio.run(scenario)


def test_title_follows_original_session(tmp_path: Path) -> None:
    async def scenario() -> None:
        provider = TitleProvider()
        async with _host(tmp_path, provider) as host:
            await _run(host, PromptCommand(id="first", prompt="Fix retries"))
            await provider.started.wait()
            original = host.host.sessions.latest()
            await _run(host, NewSessionCommand(id="new"))
            provider.release.set()
            await provider.closed.wait()
            events = await _run(host, GetSessionsCommand(id="list"))
            catalog = next(e for e in events if isinstance(e, RpcSessionsReported))
            assert catalog.selected_session_name is None
            assert original.read_name() == provider.title

    anyio.run(scenario)


def test_disabled_titles_skip_inference(tmp_path: Path) -> None:
    async def scenario() -> None:
        provider = TitleProvider()
        async with _host(tmp_path, provider, enabled=False) as host:
            await _run(host, PromptCommand(id="first", prompt="Fix retries"))
        assert [call.model for call in provider.calls] == ["gpt-6-sol"]

    anyio.run(scenario)
