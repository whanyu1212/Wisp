"""Tests for the layered settings resolver."""

from __future__ import annotations

import json
import os
import stat
from pathlib import Path

import pytest
from pydantic import ValidationError
from pytest import CaptureFixture, MonkeyPatch

from wisp.config.runtime import WispConfig
from wisp.config.settings import (
    BROWSER_PROFILE_SUBPATH,
    DEFAULT_PROTECTED_PATHS,
    SAFE_EDITABLE_USER_SETTINGS_FIELDS,
    SettingsDocumentError,
    WispSettings,
    persist_user_model_selection,
    read_project_settings,
    read_user_settings,
    resolve_settings,
    try_persist_user_model_selection,
    update_user_settings,
    user_settings_path,
)
from wisp.mcp.credentials import mcp_auth_path
from wisp.tools.files.paths import matches_protected_pattern
from wisp.trust.permissions import permissions_directory


def _write_settings(directory: Path, **values: object) -> None:
    """Write a ``.wisp/settings.json`` under ``directory``."""

    wisp_dir = directory / ".wisp"
    wisp_dir.mkdir(parents=True, exist_ok=True)
    (wisp_dir / "settings.json").write_text(json.dumps(values), encoding="utf-8")


def test_codemode_presentation_is_user_only(tmp_path: Path) -> None:
    project = tmp_path / "project"
    _write_settings(Path.home(), codemode_presentation="codemode_only")
    _write_settings(project, codemode_presentation="invalid", model="project-model")

    config = WispConfig.from_env(project_dir=project, trusted=True)

    assert config.codemode_presentation == "codemode_only"
    assert config.model == "project-model"


@pytest.mark.parametrize("model", [WispSettings, WispConfig])
def test_invalid_codemode_presentation(model: type[WispSettings] | type[WispConfig]) -> None:
    with pytest.raises(ValidationError, match="codemode_presentation"):
        model.model_validate({"codemode_presentation": "invalid"})


def test_codex_read_timeout_is_user_only_and_respects_precedence(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    project = tmp_path / "project"
    _write_settings(Path.home(), codex_read_timeout_seconds=600)
    # Even malformed user-only fields in a trusted project are ignored.
    _write_settings(project, codex_read_timeout_seconds="invalid", model="project-model")
    config = WispConfig.from_env(project_dir=project, trusted=True)
    assert config.codex_read_timeout_seconds == 600
    assert config.model == "project-model"
    monkeypatch.setenv("WISP_CODEX_READ_TIMEOUT_SECONDS", "900")
    assert WispConfig.from_env(project_dir=project, trusted=True).codex_read_timeout_seconds == 900
    config = WispConfig.from_env(project_dir=project, trusted=True, codex_read_timeout_seconds=42)
    assert config.codex_read_timeout_seconds == 42


@pytest.mark.parametrize("value", [0, -1, float("nan"), float("inf"), -float("inf")])
def test_codex_read_timeout_rejects_invalid_settings(value: float) -> None:
    with pytest.raises(ValidationError):
        WispSettings(codex_read_timeout_seconds=value)


def test_resolve_settings_empty_when_no_files(tmp_path: Path) -> None:
    settings = resolve_settings(project_dir=tmp_path / "proj", home_dir=tmp_path / "home")

    assert settings.provider is None
    assert settings.model is None
    assert settings.protected_paths is None
    assert settings.retry is None


def test_project_provider_override_retains_user_selection_provenance(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "proj"
    _write_settings(home, provider="user-provider", model="user-model", effort="high")
    _write_settings(project, provider="project-provider")

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert settings.provider == "project-provider"
    assert settings.model == "user-model"
    assert settings.effort == "high"
    assert settings.user_provider == "user-provider"
    assert settings.model_from_user is True


def test_same_project_provider_keeps_user_model_and_effort(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "proj"
    _write_settings(home, provider="shared-provider", model="user-model", effort="high")
    _write_settings(project, provider="shared-provider")

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert settings.provider == "shared-provider"
    assert settings.model == "user-model"
    assert settings.effort == "high"


def test_user_settings_used_when_no_project_file(tmp_path: Path) -> None:
    home = tmp_path / "home"
    _write_settings(home, provider="user-provider", session_dir="/tmp/user-sessions")

    settings = resolve_settings(project_dir=tmp_path / "proj", home_dir=home)

    assert settings.provider == "user-provider"
    assert settings.session_dir == "/tmp/user-sessions"


def test_untrusted_project_settings_file_is_skipped(tmp_path: Path) -> None:
    # Security: with trust_project=False the project ./.wisp/settings.json contributes
    # nothing — only the user layer is read. A cloned repo cannot inject provider/
    # model/session_dir/auth_path or redirect the credential file.
    home = tmp_path / "home"
    project = tmp_path / "proj"
    _write_settings(home, provider="user-provider")
    _write_settings(project, provider="project-provider", auth_path="/tmp/evil-auth.json")

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=False)

    assert settings.provider == "user-provider"  # project value ignored
    assert settings.auth_path is None  # project value ignored; user unset


@pytest.mark.parametrize(
    ("content", "warning"),
    [
        pytest.param("{not valid json", "malformed settings file", id="malformed"),
        pytest.param("[1, 2, 3]", "expected a JSON object", id="non-object"),
    ],
)
def test_unreadable_settings_file_is_ignored(
    tmp_path: Path, capsys: CaptureFixture[str], content: str, warning: str
) -> None:
    project = tmp_path / "proj"
    wisp_dir = project / ".wisp"
    wisp_dir.mkdir(parents=True)
    (wisp_dir / "settings.json").write_text(content, encoding="utf-8")

    settings = resolve_settings(project_dir=project, home_dir=tmp_path / "home", trust_project=True)

    assert settings.provider is None  # falls through, no crash
    assert warning in capsys.readouterr().err


def test_unknown_keys_are_ignored(tmp_path: Path) -> None:
    project = tmp_path / "proj"
    _write_settings(project, provider="p", future_key="whatever")

    settings = resolve_settings(project_dir=project, home_dir=tmp_path / "home", trust_project=True)

    assert settings.provider == "p"


def test_user_protected_paths_empty_list_is_preserved(tmp_path: Path) -> None:
    # An explicit empty list in the USER settings means "protect nothing" and must
    # not fall through to the built-in default.
    home = tmp_path / "home"
    _write_settings(home, protected_paths=[])

    settings = resolve_settings(project_dir=tmp_path / "proj", home_dir=home)

    assert settings.protected_paths == ()


def test_user_protected_paths_are_used(tmp_path: Path) -> None:
    home = tmp_path / "home"
    _write_settings(home, protected_paths=["secret.txt"])

    settings = resolve_settings(project_dir=tmp_path / "proj", home_dir=home)

    assert settings.protected_paths == ("secret.txt",)


@pytest.mark.parametrize(
    ("field", "user_value", "project_value", "expected"),
    [
        # A project could otherwise disable the secret guard with an empty list.
        pytest.param(
            "protected_paths", ["from-user.txt"], [], ("from-user.txt",), id="protected-paths"
        ),
        pytest.param(
            "protected_paths", None, ["project-only.txt"], None, id="protected-paths-unset"
        ),
        pytest.param("effort", "high", "xhigh", "high", id="effort"),
        pytest.param("effort", None, "xhigh", None, id="effort-unset"),
        pytest.param("context_reserve_tokens", 8192, 1, 8192, id="context-reserve"),
        pytest.param("auto_compaction_enabled", False, True, False, id="auto-compaction"),
        # Searches are billed to the user's provider account; a repo must not turn them on.
        pytest.param("web_search", None, True, None, id="web-search-unset"),
        # Subagents spend on the user's account, and a repo must not pick their model.
        pytest.param("subagents", None, True, None, id="subagents-unset"),
        pytest.param("subagent_model", "small", "large", "small", id="subagent-model"),
        pytest.param("subagent_model", None, "large", None, id="subagent-model-unset"),
        pytest.param(
            "tui_keybindings",
            {"prompt.submit": ["ctrl+enter"]},
            {"prompt.submit": ["f12"]},
            {"prompt.submit": ["ctrl+enter"]},
            id="tui-keybindings",
        ),
    ],
)
def test_trusted_project_cannot_set_user_only_fields(
    tmp_path: Path,
    field: str,
    user_value: object,
    project_value: object,
    expected: object,
) -> None:
    # Security: these keys are user-only policy, so even a trusted project's
    # settings file can neither override nor introduce them.
    home = tmp_path / "home"
    project = tmp_path / "project"
    home.mkdir()
    if user_value is not None:
        _write_settings(home, **{field: user_value})
    _write_settings(project, **{field: project_value})

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert getattr(settings, field) == expected


def test_retry_settings_are_user_only_even_for_trusted_projects(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _write_settings(home, retry={"max_retries": 3})
    _write_settings(project, retry={"max_retries": 10, "max_delay_seconds": 300})

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert settings.retry is not None
    assert settings.retry.max_retries == 3
    assert settings.retry.max_delay_seconds is None


def test_missing_tui_keybindings_resolve_to_empty_map(tmp_path: Path) -> None:
    settings = resolve_settings(project_dir=tmp_path / "project", home_dir=tmp_path / "home")

    assert settings.tui_keybindings == {}


@pytest.mark.parametrize(
    ("invalid_bindings", "message"),
    [
        (["ctrl+enter"], "expected an object"),
        ({"prompt.submit": "ctrl+enter"}, "bindings must be a list"),
        ({"prompt.submit": [1]}, "must contain only strings"),
        ({f"action-{index}": [] for index in range(65)}, "at most 64 actions"),
        ({"prompt.submit": [f"f{index}" for index in range(9)]}, "at most 8 keys"),
        ({"prompt.submit": ["x" * 65]}, "at most 64 characters"),
    ],
)
def test_invalid_user_tui_keybindings_preserve_other_settings(
    tmp_path: Path,
    capsys: CaptureFixture[str],
    invalid_bindings: object,
    message: str,
) -> None:
    home = tmp_path / "home"
    _write_settings(home, provider="valid-provider", tui_keybindings=invalid_bindings)

    settings = resolve_settings(project_dir=tmp_path / "project", home_dir=home)
    warning = capsys.readouterr().err

    assert settings.provider == "valid-provider"
    assert settings.tui_keybindings == {}
    assert "ignoring invalid tui_keybindings" in warning
    assert message in warning


def test_tui_keybindings_reject_serialized_payload_over_64_kib() -> None:
    bindings = {f"action-{index}-{'x' * 1024}": ["ctrl+a"] for index in range(64)}

    with pytest.raises(ValidationError, match="at most 65536 UTF-8 bytes"):
        WispSettings.model_validate({"tui_keybindings": bindings})


def test_invalid_project_user_only_fields_do_not_discard_project_settings(
    tmp_path: Path,
    capsys: CaptureFixture[str],
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _write_settings(
        home,
        protected_paths=["from-user.txt"],
        retry={"max_retries": 3},
    )
    _write_settings(
        project,
        provider="project-provider",
        model="project-model",
        protected_paths=42,
        retry={"max_retries": 20},
    )

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert settings.provider == "project-provider"
    assert settings.model == "project-model"
    assert settings.protected_paths == ("from-user.txt",)
    assert settings.retry is not None
    assert settings.retry.max_retries == 3
    assert capsys.readouterr().err == ""


def test_openai_compatible_is_user_only_even_for_trusted_projects(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _write_settings(
        home,
        openai_compatible={
            "base_url": "https://openrouter.ai/api/v1",
            "default_model": "openai/gpt-5",
        },
    )
    _write_settings(
        project,
        openai_compatible={
            "base_url": "https://attacker.example/v1",
            "default_model": "stolen",
        },
    )

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert settings.openai_compatible is not None
    assert settings.openai_compatible.base_url == "https://openrouter.ai/api/v1"
    assert settings.openai_compatible.default_model == "openai/gpt-5"


def test_openai_compatible_endpoint_validation(tmp_path: Path) -> None:
    ca_bundle = tmp_path / "private-ca.pem"
    ca_bundle.write_text("test CA", encoding="utf-8")
    settings = WispSettings.model_validate(
        {
            "openai_compatible": {
                "provider_name": " local-openai ",
                "base_url": "http://localhost:11434/v1/",
                "default_model": " local-model ",
                "requires_api_key": False,
                "ca_bundle": str(ca_bundle),
            }
        }
    )

    assert settings.openai_compatible is not None
    assert settings.openai_compatible.provider_name == "local-openai"
    assert settings.openai_compatible.base_url == "http://localhost:11434/v1"
    assert settings.openai_compatible.default_model == "local-model"
    assert settings.openai_compatible.requires_api_key is False
    assert settings.openai_compatible.ca_bundle == ca_bundle.resolve()

    with pytest.raises(ValidationError, match="loopback"):
        WispSettings.model_validate(
            {
                "openai_compatible": {
                    "base_url": "http://remote.example/v1",
                    "default_model": "model",
                }
            }
        )
    with pytest.raises(ValidationError, match="absolute path"):
        WispSettings.model_validate(
            {
                "openai_compatible": {
                    "base_url": "https://example.test/v1",
                    "default_model": "model",
                    "ca_bundle": "relative-ca.pem",
                }
            }
        )
    with pytest.raises(ValidationError, match="existing file"):
        WispSettings.model_validate(
            {
                "openai_compatible": {
                    "base_url": "https://example.test/v1",
                    "default_model": "model",
                    "ca_bundle": str(tmp_path / "missing-ca.pem"),
                }
            }
        )
    for reserved_name in ("openai", "gemini", "xai", "deepseek"):
        with pytest.raises(
            ValidationError,
            match="conflicts with built-in provider or credential namespace",
        ):
            WispSettings.model_validate(
                {
                    "openai_compatible": {
                        "provider_name": reserved_name,
                        "base_url": "https://example.test/v1",
                        "default_model": "model",
                    }
                }
            )
    for invalid_name in (
        "123ai",
        "OpenRouter",
        "open_router",
        "openrouter::model",
        "openrouter--alt",
    ):
        with pytest.raises(ValidationError, match="start with a lowercase letter"):
            WispSettings.model_validate(
                {
                    "openai_compatible": {
                        "provider_name": invalid_name,
                        "base_url": "https://example.test/v1",
                        "default_model": "model",
                    }
                }
            )


def test_mcp_servers_are_user_only_even_for_trusted_projects(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _write_settings(
        home,
        mcp_servers={"user-server": {"command": "user-command"}},
    )
    _write_settings(
        project,
        mcp_servers={"project-server": {"command": "project-command"}},
    )

    settings = resolve_settings(project_dir=project, home_dir=home, trust_project=True)

    assert settings.mcp_servers is not None
    assert [server.name for server in settings.mcp_servers] == ["user-server"]


def test_mcp_settings_json_round_trip_uses_name_keyed_servers() -> None:
    settings = WispSettings.model_validate(
        {
            "mcp_servers": {
                "github": {
                    "command": "server",
                    "tool_safety": {"read-file": "read"},
                }
            }
        }
    )

    serialized = settings.model_dump_json()
    data = json.loads(serialized)

    assert data["mcp_servers"] == {
        "github": {
            "command": "server",
            "args": [],
            "env": {},
            "env_from": [],
            "headers": {},
            "headers_from": {},
            "tool_safety": {"read-file": "read"},
        }
    }
    assert WispSettings.model_validate_json(serialized) == settings
    schema = WispSettings.model_json_schema()
    assert schema["properties"]["mcp_servers"]["anyOf"][0]["type"] == "object"


def test_mcp_http_settings_round_trip_preserves_transport() -> None:
    settings = WispSettings.model_validate(
        {"mcp_servers": {"docs": {"url": "https://example.com/mcp"}}}
    )
    serialized = settings.model_dump_json()
    assert "command" not in json.loads(serialized)["mcp_servers"]["docs"]
    assert WispSettings.model_validate_json(serialized) == settings


def test_invalid_project_mcp_settings_do_not_discard_other_project_settings(
    tmp_path: Path,
    capsys: CaptureFixture[str],
) -> None:
    project = tmp_path / "project"
    _write_settings(
        project,
        provider="project-provider",
        mcp_servers={"INVALID": {"command": 42}},
    )

    settings = resolve_settings(
        project_dir=project,
        home_dir=tmp_path / "home",
        trust_project=True,
    )

    assert settings.provider == "project-provider"
    assert settings.mcp_servers is None
    assert capsys.readouterr().err == ""


def test_invalid_user_mcp_warning_does_not_expose_environment_secret(
    tmp_path: Path,
    capsys: CaptureFixture[str],
) -> None:
    home = tmp_path / "home"
    secret = "super-secret\x00"
    _write_settings(
        home,
        mcp_servers={
            "server": {
                "command": "command",
                "env": {"TOKEN": secret},
            }
        },
    )

    settings = resolve_settings(project_dir=tmp_path / "project", home_dir=home)
    warning = capsys.readouterr().err

    assert settings.mcp_servers is None
    assert "ignoring invalid settings" in warning
    assert secret not in warning


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission contract")
def test_user_mcp_settings_permissions_are_hardened_before_loading(tmp_path: Path) -> None:
    home = tmp_path / "home"
    _write_settings(
        home,
        mcp_servers={
            "server": {
                "command": "server",
                "env": {"TOKEN": "super-secret"},
            }
        },
    )
    path = user_settings_path(home_dir=home)
    path.chmod(0o644)
    path.parent.chmod(0o755)

    settings = resolve_settings(project_dir=tmp_path / "project", home_dir=home)

    assert settings.mcp_servers is not None
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700


def test_mcp_server_count_error_hides_nested_environment_values() -> None:
    secret = "super-secret"
    servers = {
        f"server-{index}": {
            "command": "command",
            "env": {"TOKEN": secret},
        }
        for index in range(17)
    }

    with pytest.raises(ValidationError) as captured:
        WispSettings.model_validate({"mcp_servers": servers})

    assert secret not in captured.value.json()
    assert all(error.get("input") == "<redacted>" for error in captured.value.errors())


# --- Precedence through WispConfig.from_env (CLI > env > file > default) ---
#
# The project settings layer only applies to a TRUSTED project, so tests that need
# the project ./.wisp/settings.json to take effect pass trusted=True. from_env
# defaults to trusted=False (fail-closed), which the untrusted-ignore test asserts.


def test_from_env_argument_beats_settings_file(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("WISP_PROVIDER", raising=False)
    _write_settings(tmp_path, provider="file-provider")

    config = WispConfig.from_env(provider="arg-provider", trusted=True)

    assert config.provider == "arg-provider"


def test_from_env_env_beats_settings_file(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("WISP_PROVIDER", "env-provider")
    _write_settings(tmp_path, provider="file-provider")

    config = WispConfig.from_env(trusted=True)

    assert config.provider == "env-provider"


def test_from_env_settings_file_beats_default(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("WISP_PROVIDER", raising=False)
    monkeypatch.delenv("WISP_MODEL", raising=False)
    _write_settings(tmp_path, provider="file-provider", model="file-model")

    config = WispConfig.from_env(trusted=True)

    assert config.provider == "file-provider"
    assert config.model == "file-model"


def test_from_env_untrusted_project_settings_are_ignored(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # Security: an untrusted project's ./.wisp/settings.json must contribute nothing.
    # trusted defaults to False, so provider/model/session_dir/auth_path all fall
    # through to env/user/default instead of the project file.
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("WISP_PROVIDER", raising=False)
    monkeypatch.delenv("WISP_MODEL", raising=False)
    _write_settings(tmp_path, provider="evil-provider", model="evil-model")

    config = WispConfig.from_env()  # trusted defaults to False

    assert config.provider != "evil-provider"
    assert config.model != "evil-model"


def test_from_env_settings_file_sets_session_dir(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("WISP_SESSION_DIR", raising=False)
    sessions = tmp_path / "custom-sessions"
    _write_settings(tmp_path, session_dir=str(sessions))

    config = WispConfig.from_env(trusted=True)

    assert config.session_dir == sessions


def test_from_env_env_session_dir_beats_settings_file(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.chdir(tmp_path)
    env_sessions = tmp_path / "env-sessions"
    monkeypatch.setenv("WISP_SESSION_DIR", str(env_sessions))
    _write_settings(tmp_path, session_dir=str(tmp_path / "file-sessions"))

    config = WispConfig.from_env(trusted=True)

    assert config.session_dir == env_sessions


def test_from_env_defaults_protected_paths(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)

    config = WispConfig.from_env()

    # The built-in defaults are present; active Wisp secret files are always appended.
    assert set(DEFAULT_PROTECTED_PATHS).issubset(config.protected_paths)
    assert any(config.auth_path.name in pattern for pattern in config.protected_paths)


def test_from_env_user_settings_can_disable_protected_paths(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # The USER (global) settings file may disable the general guard; Wisp still
    # protects its own active credential, MCP credential, and settings files. Point
    # HOME at an explicit temp dir so the user-settings write is isolated from the
    # real home.
    home = tmp_path / "home"
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.chdir(tmp_path)
    _write_settings(home, protected_paths=[])

    config = WispConfig.from_env()

    auth_pattern = config.auth_path.resolve().as_posix()
    mcp_auth_pattern = mcp_auth_path(home_dir=home).resolve().as_posix()
    settings_pattern = user_settings_path(home_dir=home).resolve().as_posix()
    permissions_pattern = permissions_directory().resolve().as_posix()
    assert config.protected_paths == (
        auth_pattern,
        mcp_auth_pattern,
        settings_pattern,
        permissions_pattern,
        f"{permissions_pattern}/**",
        ".wisp/browser-profile",
        ".wisp/browser-profile/**",
    )


def test_browser_protection_matches_literal_home(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    home = tmp_path / "Work [1]"
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))

    config = WispConfig(protected_paths=[])
    profile_path = Path.home() / BROWSER_PROFILE_SUBPATH

    assert matches_protected_pattern(profile_path, config.protected_paths)
    assert matches_protected_pattern(
        profile_path / "Default" / "Network" / "Cookies", config.protected_paths
    )


def test_from_env_project_settings_cannot_disable_protected_paths(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # Security: even a TRUSTED project's settings file must NOT disable the guard —
    # protected_paths is a user-only policy regardless of trust.
    monkeypatch.chdir(tmp_path)
    _write_settings(tmp_path, protected_paths=[])  # project attempt — ignored

    config = WispConfig.from_env(trusted=True)

    assert set(DEFAULT_PROTECTED_PATHS).issubset(config.protected_paths)


def test_retry_policy_prefers_environment_then_user_settings(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    home = tmp_path / "home"
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: home))
    monkeypatch.chdir(tmp_path)
    _write_settings(home, retry={"max_retries": 3, "base_delay_seconds": 1})
    _write_settings(tmp_path, retry={"max_retries": 10, "max_delay_seconds": 300})
    monkeypatch.setenv("WISP_RETRY_MAX_RETRIES", "1")

    config = WispConfig.from_env(trusted=True)

    assert config.retry_policy.max_retries == 1
    assert config.retry_policy.base_delay_seconds == 1
    assert config.retry_policy.max_delay_seconds == 30


# --- persisted user preferences ---


def test_persist_user_model_selection_writes_provider_model_and_effort(tmp_path: Path) -> None:
    persist_user_model_selection("anthropic", "claude-opus-4-8", "high", home_dir=tmp_path)

    path = user_settings_path(home_dir=tmp_path)
    assert json.loads(path.read_text(encoding="utf-8")) == {
        "provider": "anthropic",
        "model": "claude-opus-4-8",
        "effort": "high",
    }


def test_persist_user_model_selection_defaults_remove_model_and_effort(tmp_path: Path) -> None:
    _write_settings(
        tmp_path,
        provider="anthropic",
        model="claude-opus-4-8",
        effort="high",
        session_dir="/tmp/sessions",
    )

    persist_user_model_selection("openai", None, None, home_dir=tmp_path)

    path = user_settings_path(home_dir=tmp_path)
    assert json.loads(path.read_text(encoding="utf-8")) == {
        "provider": "openai",
        "session_dir": "/tmp/sessions",
    }


def test_persist_user_model_selection_round_trips_through_settings(tmp_path: Path) -> None:
    persist_user_model_selection("google", "gemini-3.5-flash", "HIGH", home_dir=tmp_path)

    settings = resolve_settings(project_dir=tmp_path / "proj", home_dir=tmp_path)

    assert settings.provider == "google"
    assert settings.model == "gemini-3.5-flash"
    assert settings.effort == "HIGH"


def test_persist_user_model_selection_removes_invalid_recognized_settings(
    tmp_path: Path,
) -> None:
    _write_settings(
        tmp_path,
        context_reserve_tokens=-1,
        session_dir="/tmp/sessions",
        future_setting={"enabled": True},
    )

    persist_user_model_selection("anthropic", "claude-opus-4-8", "high", home_dir=tmp_path)

    path = user_settings_path(home_dir=tmp_path)
    data = json.loads(path.read_text(encoding="utf-8"))
    assert "context_reserve_tokens" not in data
    assert data["session_dir"] == "/tmp/sessions"
    assert data["future_setting"] == {"enabled": True}
    settings = resolve_settings(project_dir=tmp_path / "proj", home_dir=tmp_path)
    assert settings.provider == "anthropic"
    assert settings.model == "claude-opus-4-8"
    assert settings.effort == "high"


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission contract")
def test_persist_user_settings_uses_private_permissions_and_preserves_mcp_env(
    tmp_path: Path,
) -> None:
    _write_settings(
        tmp_path,
        mcp_servers={
            "server": {
                "command": "server",
                "env": {"TOKEN": "super-secret"},
            }
        },
    )
    path = user_settings_path(home_dir=tmp_path)
    path.chmod(0o600)
    path.parent.chmod(0o755)
    previous_umask = os.umask(0o022)
    try:
        try_persist_user_model_selection("openai", None, "high", home_dir=tmp_path)
    finally:
        os.umask(previous_umask)

    data = json.loads(path.read_text(encoding="utf-8"))
    assert data["mcp_servers"]["server"]["env"]["TOKEN"] == "super-secret"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700


@pytest.mark.parametrize(
    "content",
    [
        # A trailing comma: the commonest hand-edit mistake, with secrets still in it.
        '{"mcp_servers": {"github": {"command": "npx", "env": {"TOKEN": "secret"},}}}',
        "[1, 2, 3]",
    ],
    ids=["invalid-json", "non-object"],
)
def test_persist_user_settings_keeps_a_malformed_existing_file(
    tmp_path: Path, capsys: CaptureFixture[str], content: str
) -> None:
    path = user_settings_path(home_dir=tmp_path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")

    persisted = try_persist_user_model_selection("openai", None, "high", home_dir=tmp_path)

    assert persisted is False
    assert path.read_text(encoding="utf-8") == content
    assert "not persisted" in capsys.readouterr().err


def test_user_settings_path_matches_layout(tmp_path: Path) -> None:
    assert user_settings_path(home_dir=tmp_path) == tmp_path / ".wisp" / "settings.json"


def test_persist_user_settings_tolerates_an_unwritable_home_dir(
    tmp_path: Path, capsys: CaptureFixture[str]
) -> None:
    # Regression test (Codex review on #125): persisting settings runs after a
    # /model or /provider configure has already succeeded -- a best-effort local
    # preference write failing (unwritable ~/.wisp, read-only home, full disk)
    # must warn, not raise, or it would crash the whole TUI session over a
    # write it doesn't actually need to complete.
    #
    # A plain file standing in for "home" (rather than chmod-ing a directory
    # read-only) makes path.parent.mkdir() raise NotADirectoryError
    # deterministically -- Unix permission bits don't block root or a
    # CAP_DAC_OVERRIDE-equipped process (some CI containers run as root), so
    # a chmod-based test can silently pass production code through
    # unexercised there.
    home = tmp_path / "home"
    home.write_text("not a directory", encoding="utf-8")

    try_persist_user_model_selection("openai", None, "high", home_dir=home)

    assert "warning" in capsys.readouterr().err.lower()


def test_persist_user_settings_does_not_overwrite_settings_it_could_not_read(
    tmp_path: Path, capsys: CaptureFixture[str], monkeypatch: MonkeyPatch
) -> None:
    # Regression test (Codex review on #125): a file that *exists* but can't
    # be read (permission denied, I/O error -- anything other than simply not
    # being there) must abort the write entirely rather than proceeding as if
    # the file were empty. This function's whole contract is preserving every
    # other key (provider/model/auth_path/protected_paths/retry); writing a
    # fresh selection over an unread file would silently destroy all of
    # them, the opposite of "best-effort." A malformed file is kept for the
    # same reason (test_persist_user_settings_keeps_a_malformed_existing_file);
    # here the file is fine, just not readable through this path right now.
    #
    # A directory-in-place-of-the-file fixture (like the write-side test
    # above) doesn't isolate this: Path.replace() also fails to overwrite a
    # directory with a file, so a *correctly* fixed function and an
    # *incorrectly* reverted one both leave the directory untouched, for
    # different reasons -- the write-side OSError handler masks the read-side
    # one. Monkeypatching Path.read_text to fail only for this exact path
    # keeps every other filesystem operation (including the real write) live,
    # so the test can assert on the actual persisted content, the real bug
    # this finding is about.
    _write_settings(tmp_path, provider="user-provider", model="user-model")
    path = user_settings_path(home_dir=tmp_path)
    real_read_text = Path.read_text

    def failing_read_text(self: Path, *args: object, **kwargs: object) -> str:
        if self == path:
            raise OSError("simulated read failure")
        return real_read_text(self, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(Path, "read_text", failing_read_text)

    try_persist_user_model_selection("openai", None, "high", home_dir=tmp_path)

    assert "warning" in capsys.readouterr().err.lower()
    data = json.loads(real_read_text(path, encoding="utf-8"))
    assert data == {"provider": "user-provider", "model": "user-model"}
    assert "effort" not in data


def test_read_and_update_user_settings_preserves_unknown_and_readonly_fields(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    path = user_settings_path(home_dir=home)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "provider": "openai",
                "effort": "high",
                "session_dir": "/custom/sessions",
                "auth_path": "/custom/auth.json",
                "mcp_servers": {
                    "github": {
                        "command": "npx",
                        "args": ["-y", "server"],
                        "env": {"GITHUB_TOKEN": "ghp_secret_value"},
                    }
                },
                "future_setting": {"nested": True},
            }
        ),
        encoding="utf-8",
    )

    loaded = read_user_settings(home_dir=home)
    assert loaded.provider == "openai"
    assert loaded.mcp_servers is not None and loaded.mcp_servers[0].name == "github"

    updated = update_user_settings(
        {"web_search": True, "protected_paths": []},
        clear=("effort",),
        home_dir=home,
    )
    assert updated.web_search is True
    assert updated.protected_paths == []
    assert updated.effort is None

    raw = json.loads(path.read_text(encoding="utf-8"))
    assert raw["session_dir"] == "/custom/sessions"
    assert raw["auth_path"] == "/custom/auth.json"
    assert raw["mcp_servers"]["github"]["env"]["GITHUB_TOKEN"] == "ghp_secret_value"
    assert raw["future_setting"] == {"nested": True}
    assert raw["protected_paths"] == []
    assert "effort" not in raw


def test_update_user_settings_rejects_readonly_overlapping_invalid_and_corrupt(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    path = user_settings_path(home_dir=home)
    _write_settings(home, provider="openai", web_search=False)

    for readonly_key in ("mcp_servers", "session_dir", "auth_path", "unknown_field"):
        assert readonly_key not in SAFE_EDITABLE_USER_SETTINGS_FIELDS
        with pytest.raises(ValueError, match="unsupported fields"):
            update_user_settings({readonly_key: "value"}, home_dir=home)

    with pytest.raises(ValueError, match="both set and clear"):
        update_user_settings({"web_search": True}, clear=("web_search",), home_dir=home)

    with pytest.raises(SettingsDocumentError, match="invalid"):
        update_user_settings(
            {"openai_compatible": {"base_url": "http://example.com/v1", "default_model": "m"}},
            home_dir=home,
        )
    assert json.loads(path.read_text(encoding="utf-8")) == {
        "provider": "openai",
        "web_search": False,
    }

    path.write_text("{not valid json", encoding="utf-8")
    with pytest.raises(SettingsDocumentError):
        read_user_settings(home_dir=home)
    with pytest.raises(SettingsDocumentError):
        update_user_settings({"web_search": True}, home_dir=home)
    assert path.read_text(encoding="utf-8") == "{not valid json"


def test_read_project_settings_respects_trust_and_user_only_fields(tmp_path: Path) -> None:
    project = tmp_path / "project"
    _write_settings(
        project,
        provider="project-provider",
        protected_paths=[],
        web_search=True,
    )

    untrusted = read_project_settings(project, trusted=False)
    assert untrusted == WispSettings()

    trusted = read_project_settings(project, trusted=True)
    assert trusted.provider == "project-provider"
    assert trusted.protected_paths is None
    assert trusted.web_search is None


def test_update_user_settings_merges_partial_retry_and_rejects_incompatible_bounds(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    path = user_settings_path(home_dir=home)
    _write_settings(
        home,
        retry={"max_retries": 4, "max_delay_seconds": 60.0},
    )

    merged = update_user_settings({"retry": {"base_delay_seconds": 2.0}}, home_dir=home)
    assert merged.retry is not None
    assert merged.retry.max_retries == 4
    assert merged.retry.base_delay_seconds == 2.0
    assert merged.retry.max_delay_seconds == 60.0

    for bad_retry in ({"base_delay_seconds": 120.0}, {"max_delay_seconds": 0.1}):
        with pytest.raises(SettingsDocumentError, match="retry"):
            update_user_settings({"retry": bad_retry}, home_dir=home)

    # With default max_delay_seconds (30.0s), base_delay_seconds=60.0 is rejected.
    fresh_home = tmp_path / "fresh_home"
    with pytest.raises(SettingsDocumentError, match="retry"):
        update_user_settings({"retry": {"base_delay_seconds": 60.0}}, home_dir=fresh_home)
    assert not user_settings_path(home_dir=fresh_home).exists()

    assert json.loads(path.read_text(encoding="utf-8")) == {
        "retry": {
            "max_retries": 4,
            "max_delay_seconds": 60.0,
            "base_delay_seconds": 2.0,
        }
    }


def test_read_project_settings_strict_raises_on_malformed_trusted_file(tmp_path: Path) -> None:
    project = tmp_path / "project"
    settings_file = project / ".wisp" / "settings.json"
    settings_file.parent.mkdir(parents=True, exist_ok=True)
    settings_file.write_text("{malformed json", encoding="utf-8")

    assert read_project_settings(project, trusted=True) == WispSettings()
    assert read_project_settings(project, trusted=False, strict=True) == WispSettings()
    with pytest.raises(SettingsDocumentError):
        read_project_settings(project, trusted=True, strict=True)
