"""Per-launch profiles and per-response input cache diagnostics."""

from __future__ import annotations

import pytest
from click.utils import strip_ansi
from pytest import MonkeyPatch
from typer.testing import CliRunner

from wisp.cli import application
from wisp.cli.output import _format_cache_usage
from wisp.config.runtime import WispConfig
from wisp.events import TokenUsage
from wisp.rpc.configuration import _ConfigOverrides


@pytest.mark.parametrize(
    ("profile", "model", "effort"),
    [
        ("quick", "gpt-6.2-sol", "medium"),
        ("default", "gpt-6.3-astra", "high"),
        ("research", "gpt-6.3-astra", "high"),
        ("deep", "gpt-6.3-astra", "xhigh"),
        ("hardest", "gpt-6.3-astra", "max"),
    ],
)
@pytest.mark.parametrize("args", [[], ["tui"]])
def test_tui_profile_forwards_only_explicit_choices(
    monkeypatch: MonkeyPatch, args: list[str], profile: str, model: str, effort: str
) -> None:
    captured: dict[str, object] = {}
    monkeypatch.setattr(application, "_terminal_is_interactive", lambda: True)
    monkeypatch.setattr(
        application, "_run_tui_from_cli_options", lambda **kwargs: captured.update(kwargs)
    )
    result = CliRunner().invoke(
        application.app,
        [*args, "--profile", profile],
        env={"WISP_EFFORT": "low", "WISP_MODEL": "other", "WISP_WEB_SEARCH": "0"},
    )
    assert result.exit_code == 0, result.output
    config = captured["config"]
    assert isinstance(config, WispConfig)
    assert config.model == captured["user_model"] == model
    assert config.provider == captured["user_provider"] == "openai-codex"
    assert config.effort == effort
    assert not config.web_search


@pytest.mark.parametrize("mode", ["rpc", "text", "json"])
def test_profile_respects_explicit_mode_in_terminal(monkeypatch: MonkeyPatch, mode: str) -> None:
    from wisp.cli import rpc

    handshakes: list[str] = []

    async def handshake() -> bool:
        handshakes.append("rpc")
        return False

    monkeypatch.setattr(application, "_terminal_is_interactive", lambda: True)
    monkeypatch.setattr(rpc, "_negotiate_rpc_connection", handshake)
    monkeypatch.setattr(
        application, "_run_tui_from_cli_options", lambda **kwargs: pytest.fail("unexpected TUI")
    )
    result = CliRunner().invoke(application.app, ["--profile", "deep", "--mode", mode])
    assert result.exit_code == 0, result.output
    assert handshakes == (["rpc"] if mode == "rpc" else [])


@pytest.mark.parametrize("args", [["--model", "other"], ["--provider", "fake"]])
def test_profile_rejects_conflicting_options(args: list[str]) -> None:
    result = CliRunner().invoke(application.app, ["--profile", "deep", *args])
    assert result.exit_code == 2
    assert "--profile" in strip_ansi(result.output)


def test_profile_effort_survives_rpc_rebuild(monkeypatch: MonkeyPatch) -> None:
    monkeypatch.setenv("WISP_EFFORT", "low")
    options = _ConfigOverrides(provider="openai", model="gpt-6.3-astra", effort="xhigh")
    assert options.build(trusted=False).effort == "xhigh"


@pytest.mark.parametrize(
    ("provider", "inputs", "reads", "expected"),
    [
        ("openai-codex", 1000, 800, "cache: 800/1,000 input tokens reused (80.0%)"),
        ("anthropic", 150, 800, "cache: 800/1,000 input tokens reused (80.0%)"),
        ("openai", 1000, 0, "cache: 0/1,000 input tokens reused (0.0%)"),
        ("openai", 0, 0, None),
        ("openai", 100, 150, None),
        ("openai", 100, None, None),
        ("unknown", 100, 50, None),
    ],
)
def test_cache_share_respects_provider_accounting(
    provider: str, inputs: int, reads: int | None, expected: str | None
) -> None:
    usage = TokenUsage(
        input_tokens=inputs,
        cache_read_input_tokens=reads,
        cache_write_input_tokens=50 if inputs else 0,
        output_tokens=20,
        total_tokens=inputs + 20,
    )
    assert _format_cache_usage(provider, usage) == expected
