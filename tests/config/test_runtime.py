from __future__ import annotations

from pathlib import Path

import pytest
from pytest import MonkeyPatch

from wisp.config import runtime as config_module
from wisp.config.runtime import WispConfig, default_auth_path, default_session_dir
from wisp.config.settings import persist_user_model_selection
from wisp.mcp.config import McpServerConfig


def test_config_defaults_to_default_provider(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.delenv("WISP_PROVIDER", raising=False)
    monkeypatch.delenv("WISP_MODEL", raising=False)
    monkeypatch.delenv("WISP_EFFORT", raising=False)

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.provider == config_module.DEFAULT_PROVIDER
    assert config.model is None
    assert config.effort is None
    assert config.context_reserve_tokens == 16_384
    assert config.auto_compaction_enabled is True
    assert config.session_dir == tmp_path
    assert config.auth_path == default_auth_path()


def test_codex_read_timeout_defaults_and_environment(monkeypatch: MonkeyPatch) -> None:
    assert WispConfig.from_env().codex_read_timeout_seconds == 300
    monkeypatch.setenv("WISP_CODEX_READ_TIMEOUT_SECONDS", "600")
    assert WispConfig.from_env().codex_read_timeout_seconds == 600
    assert WispConfig.from_env(codex_read_timeout_seconds=42).codex_read_timeout_seconds == 42


def test_title_setting_is_user_only(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    project = tmp_path / "project"
    (project / ".wisp").mkdir(parents=True)
    (project / ".wisp/settings.json").write_text('{"auto_session_title": true}')
    (Path.home() / ".wisp").mkdir()
    (Path.home() / ".wisp/settings.json").write_text('{"auto_session_title": false}')
    assert not WispConfig.from_env(project_dir=project, trusted=True).auto_session_title
    monkeypatch.setenv("WISP_AUTO_SESSION_TITLE", "1")
    assert WispConfig.from_env(project_dir=project).auto_session_title


@pytest.mark.parametrize("value", ["0", "-1", "nan", "inf", "-inf", "not-a-number"])
def test_codex_read_timeout_rejects_invalid_environment(
    monkeypatch: MonkeyPatch, value: str
) -> None:
    monkeypatch.setenv("WISP_CODEX_READ_TIMEOUT_SECONDS", value)
    with pytest.raises(ValueError):
        WispConfig.from_env()


@pytest.mark.parametrize("value", [0, -1, float("nan"), float("inf"), -float("inf")])
def test_codex_read_timeout_rejects_invalid_config(value: float) -> None:
    with pytest.raises(ValueError):
        WispConfig(codex_read_timeout_seconds=value)


def test_config_defaults_session_dir_to_durable_home_path(monkeypatch: MonkeyPatch) -> None:
    # Sessions persist to ~/.wisp/sessions by default so transcripts survive runs
    # and can be resumed (no env override in effect).
    monkeypatch.delenv("WISP_SESSION_DIR", raising=False)

    session_dir = default_session_dir()

    assert session_dir == Path("~/.wisp/sessions").expanduser()
    assert session_dir.is_absolute()  # ~ expanded, not a literal "~"


@pytest.mark.parametrize(
    ("variable", "file_name", "field"),
    [
        pytest.param("WISP_SESSION_DIR", "sessions", "session_dir", id="session-dir"),
        pytest.param("WISP_AUTH_FILE", "auth.json", "auth_path", id="auth-path"),
    ],
)
def test_config_reads_paths_from_env(
    tmp_path: Path, monkeypatch: MonkeyPatch, variable: str, file_name: str, field: str
) -> None:
    selected = tmp_path / file_name
    monkeypatch.setenv(variable, str(selected))

    config = WispConfig.from_env()

    assert getattr(config, field) == selected


def test_config_reads_provider_model_and_effort_from_env(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    monkeypatch.setenv("WISP_PROVIDER", "openai")
    monkeypatch.setenv("WISP_MODEL", "gpt-5.5")
    monkeypatch.setenv("WISP_EFFORT", "medium")

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.provider == "openai"
    assert config.model == "gpt-5.5"
    assert config.effort == "medium"


def test_explicit_config_values_override_env(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.setenv("WISP_PROVIDER", "openai")
    monkeypatch.setenv("WISP_MODEL", "gpt-5.5")
    monkeypatch.setenv("WISP_EFFORT", "low")

    config = WispConfig.from_env(
        provider="fake",
        model="fake-model",
        effort="high",
        session_dir=tmp_path,
        auth_path=tmp_path / "auth.json",
    )

    assert config.provider == "fake"
    assert config.model == "fake-model"
    assert config.effort == "high"
    assert config.auth_path == tmp_path / "auth.json"


def test_explicit_mcp_servers_override_user_settings(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    settings_dir = home / ".wisp"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text(
        '{"mcp_servers":{"saved":{"command":"saved-command"}}}',
        encoding="utf-8",
    )
    explicit = McpServerConfig(name="explicit", command="explicit-command")

    saved_config = WispConfig.from_env(session_dir=tmp_path)
    config = WispConfig.from_env(session_dir=tmp_path, mcp_servers=(explicit,))

    assert [server.name for server in saved_config.mcp_servers] == ["saved"]
    assert config.mcp_servers == (explicit,)


def test_config_reads_openai_compatible_from_structured_env(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setenv(
        "WISP_OPENAI_COMPATIBLE_CONFIG",
        '{"base_url":"https://openrouter.ai/api/v1","default_model":"openai/gpt-5"}',
    )

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.openai_compatible is not None
    assert config.openai_compatible.base_url == "https://openrouter.ai/api/v1"
    assert config.openai_compatible.default_model == "openai/gpt-5"


def test_config_reuses_persisted_tui_model_selection_on_restart(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    for name in ("WISP_PROVIDER", "WISP_MODEL", "WISP_EFFORT"):
        monkeypatch.delenv(name, raising=False)
    home = tmp_path / "home"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    persist_user_model_selection("anthropic", "claude-opus-4-8", "high", home_dir=home)

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.provider == "anthropic"
    assert config.model == "claude-opus-4-8"
    assert config.effort == "high"


def test_model_only_user_setting_uses_default_provider(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    settings_dir = home / ".wisp"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text('{"model": "gpt-custom"}', encoding="utf-8")
    monkeypatch.delenv("WISP_PROVIDER", raising=False)
    monkeypatch.delenv("WISP_MODEL", raising=False)

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.provider == config_module.DEFAULT_PROVIDER
    assert config.model == "gpt-custom"


def test_provider_override_drops_model_only_user_setting(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    settings_dir = home / ".wisp"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text('{"model": "gpt-custom"}', encoding="utf-8")
    monkeypatch.setenv("WISP_PROVIDER", "anthropic")
    monkeypatch.delenv("WISP_MODEL", raising=False)

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.provider == "anthropic"
    assert config.model is None


def test_provider_env_override_drops_persisted_model_and_effort(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    persist_user_model_selection("openai", "gpt-5.6-sol", "high", home_dir=home)
    monkeypatch.setenv("WISP_PROVIDER", "anthropic")
    monkeypatch.delenv("WISP_MODEL", raising=False)
    monkeypatch.delenv("WISP_EFFORT", raising=False)

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.provider == "anthropic"
    assert config.model is None
    assert config.effort is None


def test_trusted_project_provider_override_drops_persisted_model_and_effort(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    persist_user_model_selection("openai", "gpt-5.6-sol", "high", home_dir=home)
    settings_dir = project / ".wisp"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text('{"provider": "anthropic"}', encoding="utf-8")

    config = WispConfig.from_env(session_dir=tmp_path, project_dir=project, trusted=True)

    assert config.provider == "anthropic"
    assert config.model is None
    assert config.effort is None


def test_env_provider_can_restore_selection_hidden_by_project_provider(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    persist_user_model_selection("openai", "gpt-5.6-sol", "high", home_dir=home)
    settings_dir = project / ".wisp"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text('{"provider": "anthropic"}', encoding="utf-8")
    monkeypatch.setenv("WISP_PROVIDER", "openai")
    monkeypatch.delenv("WISP_MODEL", raising=False)
    monkeypatch.delenv("WISP_EFFORT", raising=False)

    config = WispConfig.from_env(session_dir=tmp_path, project_dir=project, trusted=True)

    assert config.provider == "openai"
    assert config.model == "gpt-5.6-sol"
    assert config.effort == "high"


def test_config_effort_from_user_settings_file(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.delenv("WISP_EFFORT", raising=False)
    home = tmp_path / "home"
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.chdir(tmp_path)
    wisp_dir = home / ".wisp"
    wisp_dir.mkdir(parents=True)
    (wisp_dir / "settings.json").write_text('{"effort": "xhigh"}', encoding="utf-8")

    config = WispConfig.from_env(session_dir=tmp_path)

    assert config.effort == "xhigh"


def test_config_project_settings_cannot_set_effort(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # Security: effort is user-only even for a trusted project, matching
    # retry_policy -- a project must not be able to force an expensive
    # reasoning tier on every prompt just by being trusted.
    monkeypatch.delenv("WISP_EFFORT", raising=False)
    monkeypatch.chdir(tmp_path)
    wisp_dir = tmp_path / ".wisp"
    wisp_dir.mkdir(parents=True)
    (wisp_dir / "settings.json").write_text('{"effort": "xhigh"}', encoding="utf-8")

    config = WispConfig.from_env(session_dir=tmp_path, trusted=True)

    assert config.effort is None


def test_config_resolves_context_reserve_from_env_and_explicit_override(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setenv("WISP_CONTEXT_RESERVE_TOKENS", "8192")

    assert WispConfig.from_env(session_dir=tmp_path).context_reserve_tokens == 8192
    assert (
        WispConfig.from_env(
            session_dir=tmp_path,
            context_reserve_tokens=4096,
        ).context_reserve_tokens
        == 4096
    )


def test_config_resolves_auto_compaction_from_env_and_explicit_override(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setenv("WISP_AUTO_COMPACTION", "off")

    assert WispConfig.from_env(session_dir=tmp_path).auto_compaction_enabled is False
    assert (
        WispConfig.from_env(
            session_dir=tmp_path,
            auto_compaction_enabled=True,
        ).auto_compaction_enabled
        is True
    )


def test_config_resolves_web_search_off_by_default_then_settings_env_and_override(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = Path.home()
    (home / ".wisp").mkdir(parents=True)
    assert WispConfig.from_env(session_dir=tmp_path).web_search is False

    (home / ".wisp" / "settings.json").write_text('{"web_search": true}', encoding="utf-8")
    assert WispConfig.from_env(session_dir=tmp_path).web_search is True

    monkeypatch.setenv("WISP_WEB_SEARCH", "off")
    assert WispConfig.from_env(session_dir=tmp_path).web_search is False
    assert WispConfig.from_env(session_dir=tmp_path, web_search=True).web_search is True


def test_config_leaves_codemode_automatic_unless_set(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = Path.home()
    (home / ".wisp").mkdir(parents=True)
    assert WispConfig.from_env(session_dir=tmp_path).codemode is None

    (home / ".wisp" / "settings.json").write_text('{"codemode": true}', encoding="utf-8")
    assert WispConfig.from_env(session_dir=tmp_path).codemode is True

    monkeypatch.setenv("WISP_CODEMODE", "0")
    assert WispConfig.from_env(session_dir=tmp_path).codemode is False
    assert WispConfig.from_env(session_dir=tmp_path, codemode=True).codemode is True


def test_codemode_presentation_precedence(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    settings_path = Path.home() / ".wisp" / "settings.json"
    settings_path.parent.mkdir(parents=True)
    assert WispConfig.from_env(session_dir=tmp_path).codemode_presentation == "direct_and_codemode"

    settings_path.write_text('{"codemode_presentation": "codemode_only"}', encoding="utf-8")
    assert WispConfig.from_env(session_dir=tmp_path).codemode_presentation == "codemode_only"

    monkeypatch.setenv("WISP_CODEMODE_PRESENTATION", "direct_and_codemode")
    assert WispConfig.from_env(session_dir=tmp_path).codemode_presentation == "direct_and_codemode"
    config = WispConfig.from_env(session_dir=tmp_path, codemode_presentation="codemode_only")
    assert config.codemode_presentation == "codemode_only"


@pytest.mark.parametrize("value", ["", "only", "true"])
def test_invalid_presentation_environment(
    tmp_path: Path, monkeypatch: MonkeyPatch, value: str
) -> None:
    monkeypatch.setenv("WISP_CODEMODE_PRESENTATION", value)
    with pytest.raises(ValueError, match="WISP_CODEMODE_PRESENTATION"):
        WispConfig.from_env(session_dir=tmp_path)


def test_wake_left_to_frontend(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    """Unset, waking is None so the frontend picks; settings, env and overrides decide."""

    home = Path.home()
    (home / ".wisp").mkdir(parents=True)
    assert WispConfig.from_env(session_dir=tmp_path).wake_on_process_exit is None

    (home / ".wisp" / "settings.json").write_text(
        '{"wake_on_process_exit": false}', encoding="utf-8"
    )
    assert WispConfig.from_env(session_dir=tmp_path).wake_on_process_exit is False

    monkeypatch.setenv("WISP_WAKE_ON_PROCESS_EXIT", "1")
    assert WispConfig.from_env(session_dir=tmp_path).wake_on_process_exit is True
    config = WispConfig.from_env(session_dir=tmp_path, wake_on_process_exit=False)
    assert config.wake_on_process_exit is False


def test_config_keeps_subagents_off_unless_set(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    home = Path.home()
    (home / ".wisp").mkdir(parents=True)
    assert WispConfig.from_env(session_dir=tmp_path).subagents is False

    (home / ".wisp" / "settings.json").write_text('{"subagents": true}', encoding="utf-8")
    assert WispConfig.from_env(session_dir=tmp_path).subagents is True

    monkeypatch.setenv("WISP_SUBAGENTS", "0")
    assert WispConfig.from_env(session_dir=tmp_path).subagents is False
    assert WispConfig.from_env(session_dir=tmp_path, subagents=True).subagents is True


def test_config_reads_subagent_model(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    home = Path.home()
    (home / ".wisp").mkdir(parents=True)
    assert WispConfig.from_env(session_dir=tmp_path).subagent_model is None

    (home / ".wisp" / "settings.json").write_text('{"subagent_model": "small"}', encoding="utf-8")
    assert WispConfig.from_env(session_dir=tmp_path).subagent_model == "small"

    monkeypatch.setenv("WISP_SUBAGENT_MODEL", "smaller")
    assert WispConfig.from_env(session_dir=tmp_path).subagent_model == "smaller"
    assert WispConfig.from_env(session_dir=tmp_path, subagent_model="mine").subagent_model == "mine"


def test_config_rejects_invalid_auto_compaction_env(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.setenv("WISP_AUTO_COMPACTION", "sometimes")

    with pytest.raises(ValueError, match="WISP_AUTO_COMPACTION must be one of"):
        WispConfig.from_env(session_dir=tmp_path)


def test_config_resolves_mcp_tool_exposure(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    home = Path.home()
    (home / ".wisp").mkdir(parents=True)
    project = tmp_path / "project"
    (project / ".wisp").mkdir(parents=True)
    # A trusted project cannot switch it on: exposure is user-only.
    (project / ".wisp" / "settings.json").write_text(
        '{"mcp_tool_exposure": "on_demand"}', encoding="utf-8"
    )

    def exposure() -> str:
        return WispConfig.from_env(
            session_dir=tmp_path, project_dir=project, trusted=True
        ).mcp_tool_exposure

    assert exposure() == "auto"
    (home / ".wisp" / "settings.json").write_text(
        '{"mcp_tool_exposure": "on_demand"}', encoding="utf-8"
    )
    assert exposure() == "on_demand"
    monkeypatch.setenv("WISP_MCP_TOOL_EXPOSURE", " Direct ")
    assert exposure() == "direct"
    monkeypatch.setenv("WISP_MCP_TOOL_EXPOSURE", "lazy")
    with pytest.raises(
        ValueError, match="WISP_MCP_TOOL_EXPOSURE must be one of: auto, direct, on_demand"
    ):
        exposure()
