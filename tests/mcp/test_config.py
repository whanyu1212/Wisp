"""Tests for MCP server configuration contracts."""

from __future__ import annotations

import json

import pytest
from pydantic import ValidationError

from wisp.config.runtime import WispConfig
from wisp.mcp import config as mcp_config_module
from wisp.mcp.config import McpServerConfig, is_tool_safety_name


def test_mcp_server_config_normalizes_nested_mappings() -> None:
    server = McpServerConfig.model_validate(
        {
            "name": "github",
            "command": "docker",
            "args": ["run", "--rm"],
            "env": {"Z_TOKEN": "z", "A_TOKEN": "a"},
            "env_from": ["USER_TOKEN", "GITHUB_TOKEN"],
            "tool_safety": {"write-file": "mutating", "read-file": "read"},
        }
    )

    assert server.args == ("run", "--rm")
    assert [(name, value.get_secret_value()) for name, value in server.env] == [
        ("A_TOKEN", "a"),
        ("Z_TOKEN", "z"),
    ]
    assert server.env_from == ("GITHUB_TOKEN", "USER_TOKEN")
    assert server.tool_safety == (("read-file", "read"), ("write-file", "mutating"))


def test_mcp_server_config_accepts_native_https_transport() -> None:
    server = McpServerConfig(
        name="docs",
        url="https://developers.openai.com/mcp",
        tool_safety={"search_openai_docs": "read"},
    )

    assert server.command is None
    assert server.url == "https://developers.openai.com/mcp"
    assert McpServerConfig.model_validate_json(server.model_dump_json()) == server


@pytest.mark.parametrize(
    "values",
    [
        {},
        {"command": "server", "url": "https://example.com/mcp"},
        {"url": "https://example.com/mcp", "args": ["unused"]},
        {"url": "https://example.com/mcp", "env": {"TOKEN": "unused"}},
        {"url": "http://example.com/mcp"},
        {"url": "https://user:secret@example.com/mcp"},
        {"url": "https://example.com/mcp?secret=value"},
        {"url": "https://example.com/mcp#fragment"},
        {"url": "https://example.com/mcp", "env_from": ["TOKEN"]},
        {"url": "https://:443/mcp"},
        {"url": "https://example.com:bad/mcp"},
        {"url": "https://example.com:65536/mcp"},
        {"url": "https://example.com:0/mcp"},
        {"url": "https://example.com:/mcp"},
        {"url": "https://example.com/\x00mcp"},
        {"url": "https://example.com/\nmcp"},
        {"url": "https://exa mple.com/mcp"},
    ],
)
def test_mcp_server_config_rejects_invalid_transport_combinations(
    values: dict[str, object],
) -> None:
    with pytest.raises(ValidationError):
        McpServerConfig(name="server", **values)


@pytest.mark.parametrize("host", ["localhost", "127.0.0.1", "[::1]"])
def test_mcp_http_accepts_loopback_development_endpoints(host: str) -> None:
    url = f"http://{host}:8123/mcp"
    assert McpServerConfig(name="local", url=url).url == url


def test_mcp_server_config_is_frozen_and_hides_literal_environment() -> None:
    server = McpServerConfig(
        name="github",
        command="server",
        env={"TOKEN": "super-secret"},
    )

    with pytest.raises(ValidationError, match="frozen"):
        server.command = "other"  # type: ignore[misc]

    assert "super-secret" not in repr(server)
    assert "super-secret" not in repr(WispConfig(mcp_servers=(server,)))
    assert "super-secret" not in server.model_dump_json()


def test_mcp_server_config_json_round_trip_uses_mapping_shapes() -> None:
    server = McpServerConfig(
        name="github",
        command="server",
        tool_safety={"write-file": "mutating", "read-file": "read"},
    )

    serialized = server.model_dump_json()
    data = json.loads(serialized)

    assert data["env"] == {}
    assert data["tool_safety"] == {"read-file": "read", "write-file": "mutating"}
    assert McpServerConfig.model_validate_json(serialized) == server
    schema = McpServerConfig.model_json_schema()
    assert schema["properties"]["env"]["type"] == "object"
    assert schema["properties"]["tool_safety"]["type"] == "object"

    config = WispConfig(mcp_servers=(server,))
    assert WispConfig.model_validate_json(config.model_dump_json()) == config


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("name", "Uppercase"),
        ("command", "   "),
        ("command", "bad\x00command"),
        ("args", ["bad\x00argument"]),
        ("args", ["argument"] * 65),
        ("env", {"INVALID-NAME": "value"}),
        ("env", [["TOKEN", "value"]]),
        ("env_from", ["TOKEN", "TOKEN"]),
        ("tool_safety", {"tool": "safe"}),
        ("unknown", True),
    ],
)
def test_mcp_server_config_rejects_invalid_values(field: str, value: object) -> None:
    data: dict[str, object] = {"name": "server", "command": "command", field: value}

    with pytest.raises(ValidationError):
        McpServerConfig.model_validate(data)


def test_mcp_server_config_rejects_overlapping_environment_sources() -> None:
    with pytest.raises(ValidationError, match="env and env_from"):
        McpServerConfig(
            name="server",
            command="command",
            env={"TOKEN": "literal"},
            env_from=("TOKEN",),
        )


@pytest.mark.parametrize(
    "values",
    [
        {"env": {"Path": "first", "PATH": "second"}},
        {"env_from": ["Path", "PATH"]},
        {"env": {"Path": "literal"}, "env_from": ["PATH"]},
    ],
)
def test_windows_environment_names_are_case_insensitive(
    values: dict[str, object],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(mcp_config_module, "_ENVIRONMENT_NAMES_CASE_INSENSITIVE", True)

    with pytest.raises(ValidationError):
        McpServerConfig(name="server", command="command", **values)


def test_mcp_validation_error_hides_environment_value() -> None:
    secret = "super-secret\x00"

    with pytest.raises(ValidationError) as captured:
        McpServerConfig(
            name="server",
            command="command",
            env={"TOKEN": secret},
        )

    assert secret not in str(captured.value)
    assert secret not in captured.value.json()
    assert all(error.get("input") == "<redacted>" for error in captured.value.errors())


def test_mcp_length_validation_error_hides_environment_value() -> None:
    secret = "s" * 16_385

    with pytest.raises(ValidationError) as captured:
        McpServerConfig(
            name="server",
            command="command",
            env={"TOKEN": secret},
        )

    assert secret not in captured.value.json()
    assert all(error.get("input") == "<redacted>" for error in captured.value.errors())


def test_wisp_config_sorts_and_rejects_duplicate_server_names() -> None:
    alpha = McpServerConfig(name="alpha", command="alpha-server")
    beta = McpServerConfig(name="beta", command="beta-server")

    config = WispConfig(mcp_servers=(beta, alpha))

    assert config.mcp_servers == (alpha, beta)
    with pytest.raises(ValidationError, match="names must be unique"):
        WispConfig(mcp_servers=(alpha, alpha))


def test_duplicate_server_error_hides_nested_environment_values() -> None:
    secret = "super-secret"

    with pytest.raises(ValidationError) as captured:
        WispConfig.model_validate(
            {
                "mcp_servers": [
                    {
                        "name": "duplicate",
                        "command": "first",
                        "env": {"TOKEN": secret},
                    },
                    {
                        "name": "duplicate",
                        "command": "second",
                        "env": {"TOKEN": secret},
                    },
                ]
            }
        )

    assert secret not in captured.value.json()
    assert all(error.get("input") == "<redacted>" for error in captured.value.errors())


def test_wisp_config_limits_server_count() -> None:
    servers = tuple(
        McpServerConfig(name=f"server-{index}", command="command") for index in range(17)
    )

    with pytest.raises(ValidationError):
        WispConfig(mcp_servers=servers)


def _http(**headers: object) -> McpServerConfig:
    return McpServerConfig.model_validate(
        {"name": "linear", "url": "https://mcp.linear.app/mcp", **headers}
    )


def test_http_headers_keep_values_hidden_and_forwarded_templates_visible() -> None:
    server = _http(
        headers={"X-Workspace": "secret-workspace-id"},
        headers_from={"Authorization": "Bearer ${LINEAR_API_KEY}"},
    )

    assert "secret-workspace-id" not in repr(server)
    dumped = json.loads(server.model_dump_json())
    assert dumped["headers"] == {"X-Workspace": "**********"}
    assert dumped["headers_from"] == {"Authorization": "Bearer ${LINEAR_API_KEY}"}
    assert mcp_config_module.header_template_variable("Bearer ${LINEAR_API_KEY}") == (
        "Bearer",
        "LINEAR_API_KEY",
    )
    assert mcp_config_module.header_template_variable("${TOKEN}") == (None, "TOKEN")


@pytest.mark.parametrize(
    "headers",
    [
        # Header injection through a line break or other control character.
        {"headers": {"X-Key": "abc\r\nX-Injected: yes"}},
        {"headers": {"X-Key": "abc\x00"}},
        # Values HTTP clients refuse to send.
        {"headers": {"Authorization": "Bearer "}},
        {"headers": {"X-Key": " abc"}},
        {"headers": {"X-Key": ""}},
        # Headers the transport or the MCP protocol manages.
        {"headers": {"Host": "evil.example"}},
        {"headers_from": {"mcp-session-id": "${SESSION}"}},
        {"headers": {"Accept-Encoding": "gzip"}},
        {"headers_from": {"Last-Event-ID": "${EVENT}"}},
        # Not a header name.
        {"headers": {"Bad Name": "x"}},
        # The same header twice, in any case, across both maps.
        {"headers": {"authorization": "x"}, "headers_from": {"Authorization": "${TOKEN}"}},
        # A visible template that could carry a literal credential.
        {"headers_from": {"Authorization": "Bearer sk-live-123 ${TOKEN}"}},
        {"headers_from": {"Authorization": "Bearer lin_api_abcdef"}},
        {"headers_from": {"Authorization": "Token1 ${TOKEN}"}},
        {"headers_from": {"Authorization": "${TOKEN} extra"}},
        {"headers_from": {"Authorization": "$TOKEN"}},
    ],
)
def test_invalid_http_headers_are_rejected_without_echoing_values(
    headers: dict[str, object],
) -> None:
    with pytest.raises(ValidationError) as caught:
        _http(**headers)
    assert "sk-live-123" not in str(caught.value)
    assert "X-Injected" not in str(caught.value)


def test_stdio_servers_take_no_headers() -> None:
    with pytest.raises(ValidationError, match="stdio MCP servers do not accept headers"):
        McpServerConfig(name="x", command="npx", headers_from=(("Authorization", "${TOKEN}"),))


@pytest.mark.parametrize(
    ("name", "valid"),
    [
        ("x", True),
        ("x" * 128, True),
        ("x" * 129, False),
        ("", False),
        ("  ", False),
        ("a\x00b", False),
    ],
    ids=["shortest", "longest", "too-long", "empty", "blank", "nul"],
)
def test_tool_safety_name_limits(name: str, valid: bool) -> None:
    """Hints are offered only for names a `tool_safety` entry can hold."""

    assert is_tool_safety_name(name) is valid
    if valid:
        McpServerConfig(name="s", command="x", tool_safety={name: "read"})
    else:
        with pytest.raises(ValidationError):
            McpServerConfig(name="s", command="x", tool_safety={name: "read"})


@pytest.mark.parametrize("timeout", [True, "45", 0, -1, 301, float("nan"), float("inf")])
def test_invalid_startup_timeout_is_rejected(timeout: object) -> None:
    with pytest.raises(ValidationError):
        McpServerConfig.model_validate(
            {"name": "slow", "command": "fixture", "startup_timeout_seconds": timeout}
        )
