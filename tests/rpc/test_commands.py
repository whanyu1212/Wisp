from __future__ import annotations

import json

import pytest
from pydantic import ValidationError

from wisp.rpc import (
    BeginDeviceCodeCommand,
    CheckUpdateCommand,
    ClearQueueCommand,
    CloneSessionCommand,
    CompactCommand,
    ConfigureCommand,
    DeleteSessionCommand,
    DisconnectProviderCommand,
    FollowUpCommand,
    ForgetTrustCommand,
    ForkSessionCommand,
    GetCommandsCommand,
    GetConnectionCatalogCommand,
    GetMcpStatusCommand,
    GetMessagesCommand,
    GetModelCatalogCommand,
    GetQueueStateCommand,
    GetSessionsCommand,
    GetSessionStatsCommand,
    GetSessionTreeCommand,
    GetSettingsCommand,
    GetSkillsCommand,
    GetStateCommand,
    GetTrustCommand,
    InstallUpdateCommand,
    NavigateSessionTreeCommand,
    PopQueueCommand,
    RpcOpenAICompatibleSettingsInput,
    RpcRetrySettingsInput,
    SelectSessionCommand,
    SetQueueModeCommand,
    SetSessionNameCommand,
    SetTrustCommand,
    SteerCommand,
    StoreApiKeyCommand,
    UnrevertSessionTreeCommand,
    UpdateSettingsCommand,
)
from wisp.rpc.commands import (
    MAX_RPC_API_KEY_CHARS,
    MAX_RPC_COMMAND_ID_CHARS,
    MAX_RPC_IMAGE_BASE64_CHARS,
    MAX_RPC_MESSAGE_IMAGES,
    ApprovalCommand,
    PromptCommand,
    RpcCommand,
    RpcCommandAdapter,
    SetCodemodeCommand,
    TrustCommand,
    detach_secret_fields,
    rpc_command_from_json,
    rpc_command_payload_size,
    take_store_api_key,
)


def test_rpc_commands_serialize_as_jsonl_and_parse() -> None:
    command = ApprovalCommand(
        id="approval-1",
        call_id="call-1",
        approved=False,
        reason="not safe",
    )

    line = command.to_json_line()

    assert line.endswith("\n")
    assert json.loads(line) == {
        "id": "approval-1",
        "type": "approval",
        "call_id": "call-1",
        "approved": False,
        "reason": "not safe",
    }
    assert rpc_command_from_json(line) == command


def test_rpc_commands_bound_ids_that_are_echoed_in_server_events() -> None:
    with pytest.raises(ValidationError, match="String should have at most 256 characters"):
        PromptCommand(id="x" * (MAX_RPC_COMMAND_ID_CHARS + 1), prompt="hello")


@pytest.mark.parametrize("instructions", [None, "Keep exact paths"])
def test_compact_command_serializes_as_jsonl_and_parses(
    instructions: str | None,
) -> None:
    command = CompactCommand(id="compact-1", instructions=instructions)

    line = command.to_json_line()

    expected: dict[str, object] = {"id": "compact-1", "type": "compact"}
    if instructions is not None:
        expected["instructions"] = instructions
    assert json.loads(line) == expected
    assert rpc_command_from_json(line) == command


@pytest.mark.parametrize(
    ("command", "command_type"),
    [
        (GetSessionStatsCommand(id="query-1"), "get_session_stats"),
        (GetStateCommand(id="query-1"), "get_state"),
        (GetCommandsCommand(id="query-1"), "get_commands"),
        (GetModelCatalogCommand(id="query-1"), "get_model_catalog"),
        (GetConnectionCatalogCommand(id="query-1"), "get_connection_catalog"),
        (GetSkillsCommand(id="query-1"), "get_skills"),
        (GetMcpStatusCommand(id="query-1"), "get_mcp_status"),
    ],
    ids=lambda value: value if isinstance(value, str) else type(value).__name__,
)
def test_id_only_commands_serialize_canonically(command: RpcCommand, command_type: str) -> None:
    line = command.to_json_line()

    assert line == f'{{"id":"query-1","type":"{command_type}"}}\n'
    assert rpc_command_from_json(line) == command


def test_store_api_key_command_serializes_but_redacts_repr() -> None:
    command = StoreApiKeyCommand(id="store-1", provider="anthropic", api_key="sentinel-secret")

    assert json.loads(command.to_json_line()) == {
        "id": "store-1",
        "type": "store_api_key",
        "provider": "anthropic",
        "api_key": "sentinel-secret",
    }
    assert "sentinel-secret" not in repr(command)
    assert "sentinel-secret" not in str(command)
    assert rpc_command_from_json(command.to_json_line()) == command

    detached = detach_secret_fields(command.model_dump(exclude_none=True))
    assert "sentinel-secret" not in repr(detached)
    assert rpc_command_payload_size(detached) > len("sentinel-secret")
    assert take_store_api_key(detached) == "sentinel-secret"
    assert "_api_key" not in detached


def test_store_api_key_validation_errors_redact_the_input() -> None:
    secret = "sentinel-secret-" + "s" * MAX_RPC_API_KEY_CHARS
    payload = json.dumps({"type": "store_api_key", "provider": "anthropic", "api_key": secret})

    with pytest.raises(ValidationError) as direct:
        StoreApiKeyCommand(provider="anthropic", api_key=secret)
    with pytest.raises(ValidationError) as parsed:
        rpc_command_from_json(payload)

    for error in (direct.value, parsed.value):
        assert secret not in str(error)
        assert secret not in error.json()


def test_disconnect_and_device_code_commands_serialize() -> None:
    disconnect = DisconnectProviderCommand(id="disconnect-1", provider="anthropic")
    begin = BeginDeviceCodeCommand(id="device-1", provider="openai-codex")

    assert json.loads(disconnect.to_json_line()) == {
        "id": "disconnect-1",
        "type": "disconnect_provider",
        "provider": "anthropic",
    }
    assert json.loads(begin.to_json_line()) == {
        "id": "device-1",
        "type": "begin_device_code",
        "provider": "openai-codex",
    }


@pytest.mark.parametrize(
    ("command", "expected"),
    [
        pytest.param(
            GetMessagesCommand(
                id="messages-1",
                session_id="session-1",
                limit=25,
                before_entry_id="entry-1",
            ),
            {
                "id": "messages-1",
                "type": "get_messages",
                "session_id": "session-1",
                "limit": 25,
                "before_entry_id": "entry-1",
            },
            id="backward-cursor",
        ),
        pytest.param(
            GetMessagesCommand(id="messages-2", after_entry_id="entry-1"),
            {
                "id": "messages-2",
                "type": "get_messages",
                "limit": 200,
                "after_entry_id": "entry-1",
            },
            id="forward-cursor",
        ),
        pytest.param(
            GetMessagesCommand(id="messages-live", allow_during_prompt=True),
            {
                "id": "messages-live",
                "type": "get_messages",
                "limit": 200,
                "allow_during_prompt": True,
            },
            id="active-prompt-read",
        ),
        pytest.param(
            GetMessagesCommand(
                id="messages-detail",
                session_id="session-1",
                limit=1,
                entry_ids=("tool-result-1",),
                complete_structure=True,
                full_content=True,
                allow_during_prompt=True,
            ),
            {
                "id": "messages-detail",
                "type": "get_messages",
                "session_id": "session-1",
                "limit": 1,
                "entry_ids": ["tool-result-1"],
                "complete_structure": True,
                "full_content": True,
                "allow_during_prompt": True,
            },
            id="full-content-lookup",
        ),
    ],
)
def test_get_messages_command_serializes_as_jsonl_and_parses(
    command: GetMessagesCommand, expected: dict[str, object]
) -> None:
    assert json.loads(command.to_json_line()) == expected
    assert rpc_command_from_json(command.to_json_line()) == command


def test_get_messages_command_rejects_invalid_bounds() -> None:
    with pytest.raises(ValidationError):
        GetMessagesCommand(limit=True)
    with pytest.raises(ValidationError):
        GetMessagesCommand(limit="2")
    with pytest.raises(ValidationError):
        GetMessagesCommand(limit=0)
    with pytest.raises(ValidationError):
        GetMessagesCommand(limit=501)
    with pytest.raises(ValidationError):
        GetMessagesCommand(session_id="")
    with pytest.raises(ValidationError):
        GetMessagesCommand(before_entry_id="")
    with pytest.raises(ValidationError):
        GetMessagesCommand(after_entry_id="")
    with pytest.raises(ValidationError, match="mutually exclusive"):
        GetMessagesCommand(before_entry_id="before", after_entry_id="after")
    with pytest.raises(ValidationError, match="cannot be combined"):
        GetMessagesCommand(entry_ids=("entry",), before_entry_id="before")
    with pytest.raises(ValidationError, match="requires exact entry IDs"):
        GetMessagesCommand(full_content=True)
    with pytest.raises(ValidationError, match="exactly one entry ID"):
        GetMessagesCommand(entry_ids=("one", "two"), full_content=True)
    with pytest.raises(ValidationError, match="must be unique"):
        GetMessagesCommand(entry_ids=("entry", "entry"))


def test_get_sessions_command_serializes_as_jsonl_and_parses() -> None:
    command = GetSessionsCommand(id="sessions-1", limit=25)

    assert json.loads(command.to_json_line()) == {
        "id": "sessions-1",
        "type": "get_sessions",
        "limit": 25,
    }
    assert rpc_command_from_json(command.to_json_line()) == command


def test_get_sessions_command_rejects_invalid_bounds() -> None:
    with pytest.raises(ValidationError):
        GetSessionsCommand(limit=True)
    with pytest.raises(ValidationError):
        GetSessionsCommand(limit="2")
    with pytest.raises(ValidationError):
        GetSessionsCommand(limit=-1)
    with pytest.raises(ValidationError):
        GetSessionsCommand(limit=201)


def test_select_session_command_serializes_as_jsonl_and_parses() -> None:
    command = SelectSessionCommand(id="select-1", session_id="session-1")

    assert json.loads(command.to_json_line()) == {
        "id": "select-1",
        "type": "select_session",
        "session_id": "session-1",
    }
    assert rpc_command_from_json(command.to_json_line()) == command


def test_select_session_command_rejects_invalid_id() -> None:
    with pytest.raises(ValidationError):
        SelectSessionCommand(session_id="")


def test_session_derivation_commands_serialize_as_jsonl_and_parse() -> None:
    clone = CloneSessionCommand(id="clone-1")
    fork = ForkSessionCommand(id="fork-1", entry_id="entry-1", expected_active_leaf_id="entry-2")

    assert json.loads(clone.to_json_line()) == {
        "id": "clone-1",
        "type": "clone_session",
    }
    assert json.loads(fork.to_json_line()) == {
        "id": "fork-1",
        "type": "fork_session",
        "entry_id": "entry-1",
        "expected_active_leaf_id": "entry-2",
    }
    assert rpc_command_from_json(clone.to_json_line()) == clone
    assert rpc_command_from_json(fork.to_json_line()) == fork


def test_fork_command_rejects_empty_ids() -> None:
    with pytest.raises(ValidationError):
        ForkSessionCommand(entry_id="")
    with pytest.raises(ValidationError):
        ForkSessionCommand(entry_id="entry-1", expected_active_leaf_id="")


def test_session_tree_commands_serialize_as_jsonl_and_parse() -> None:
    get_tree = GetSessionTreeCommand(
        id="tree-1",
        limit=25,
        after_entry_id="entry-1",
        view="prompts",
    )
    navigate = NavigateSessionTreeCommand(id="navigate-1", entry_id="entry-2")
    unrevert = UnrevertSessionTreeCommand(id="unrevert-1")

    assert json.loads(get_tree.to_json_line()) == {
        "id": "tree-1",
        "type": "get_session_tree",
        "limit": 25,
        "after_entry_id": "entry-1",
        "view": "prompts",
    }
    assert json.loads(navigate.to_json_line()) == {
        "id": "navigate-1",
        "type": "navigate_session_tree",
        "entry_id": "entry-2",
    }
    assert json.loads(unrevert.to_json_line()) == {
        "id": "unrevert-1",
        "type": "unrevert_session_tree",
    }
    assert rpc_command_from_json(get_tree.to_json_line()) == get_tree
    assert rpc_command_from_json('{"type":"get_session_tree"}') == GetSessionTreeCommand(
        view="tree"
    )
    assert rpc_command_from_json(navigate.to_json_line()) == navigate
    assert rpc_command_from_json(unrevert.to_json_line()) == unrevert


def test_session_tree_commands_reject_invalid_fields() -> None:
    for limit in (True, "2", 0, 501):
        with pytest.raises(ValidationError):
            GetSessionTreeCommand(limit=limit)  # type: ignore[arg-type]
    with pytest.raises(ValidationError):
        GetSessionTreeCommand(after_entry_id="")
    with pytest.raises(ValidationError):
        GetSessionTreeCommand(view="all")  # type: ignore[arg-type]
    with pytest.raises(ValidationError):
        NavigateSessionTreeCommand(entry_id="")


def test_set_session_name_command_serializes_as_jsonl_and_parses() -> None:
    command = SetSessionNameCommand(
        id="name-1",
        name="  first\r\nname  ",
        session_id="session-1",
    )

    assert json.loads(command.to_json_line()) == {
        "id": "name-1",
        "type": "set_session_name",
        "name": "  first\r\nname  ",
        "session_id": "session-1",
    }
    assert rpc_command_from_json(command.to_json_line()) == command
    assert json.loads(SetSessionNameCommand(id="clear-1", name="").to_json_line()) == {
        "id": "clear-1",
        "type": "set_session_name",
        "name": "",
    }
    with pytest.raises(ValidationError, match="String should have at least 1 character"):
        SetSessionNameCommand(name="ok", session_id="")


@pytest.mark.parametrize(
    ("command", "expected"),
    [
        (SteerCommand(id="steer-1", content="redirect"), {"content": "redirect"}),
        (FollowUpCommand(id="follow-1", content="continue"), {"content": "continue"}),
        (GetQueueStateCommand(id="state-1"), {}),
        (
            SetQueueModeCommand(id="mode-1", kind="steering", mode="all"),
            {"kind": "steering", "mode": "all"},
        ),
        (PopQueueCommand(id="pop-1", kind="follow_up"), {"kind": "follow_up"}),
        (ClearQueueCommand(id="clear-1"), {}),
        (ClearQueueCommand(id="clear-2", kind="steering"), {"kind": "steering"}),
    ],
)
def test_queue_commands_serialize_as_jsonl_and_parse(
    command: RpcCommand,
    expected: dict[str, object],
) -> None:
    payload = json.loads(command.to_json_line())

    assert payload == {"id": command.id, "type": command.type, **expected}
    assert rpc_command_from_json(command.to_json_line()) == command


@pytest.mark.parametrize(
    "line",
    [
        '{"type":"set_queue_mode","kind":"unknown","mode":"all"}',
        '{"type":"set_queue_mode","kind":"steering","mode":"invalid"}',
        '{"type":"pop_queue","kind":"unknown"}',
        '{"type":"clear_queue","kind":"unknown"}',
    ],
)
def test_typed_queue_commands_reject_invalid_kinds_and_modes(line: str) -> None:
    with pytest.raises(ValueError):
        rpc_command_from_json(line)


def test_approval_scope_serializes_only_when_selected() -> None:
    scoped = ApprovalCommand(
        id="approval-1",
        call_id="call-1",
        approved=True,
        scope="tool_session",
    )

    assert json.loads(scoped.to_json_line()) == {
        "id": "approval-1",
        "type": "approval",
        "call_id": "call-1",
        "approved": True,
        "scope": "tool_session",
    }
    assert "scope" not in json.loads(
        ApprovalCommand(call_id="call-1", approved=True).to_json_line()
    )


@pytest.mark.parametrize(
    ("command", "expected"),
    [
        pytest.param(
            TrustCommand(id="trust-1", request_id="req-1", trusted=True),
            {"id": "trust-1", "type": "trust", "request_id": "req-1", "trusted": True},
            id="trusted",
        ),
        pytest.param(
            TrustCommand(
                id="trust-1",
                request_id="req-1",
                trusted=False,
                reason="Trust prompt closed",
                transient=True,
            ),
            {
                "id": "trust-1",
                "type": "trust",
                "request_id": "req-1",
                "trusted": False,
                "reason": "Trust prompt closed",
                "transient": True,
            },
            id="transient-untrusted",
        ),
    ],
)
def test_trust_command_serializes_as_jsonl_and_parses(
    command: TrustCommand, expected: dict[str, object]
) -> None:
    line = command.to_json_line()

    assert json.loads(line) == expected
    assert rpc_command_from_json(line) == command


def test_rpc_commands_allow_protocol_optional_id() -> None:
    command = PromptCommand(prompt="hello")

    line = command.to_json_line()
    parsed = rpc_command_from_json('{"type":"prompt","prompt":"hello"}')

    assert json.loads(line) == {"type": "prompt", "prompt": "hello"}
    assert command.id is None
    assert parsed == command


@pytest.mark.parametrize(
    "images",
    [[], ["aGk="] * (MAX_RPC_MESSAGE_IMAGES + 1), [""], ["a" * (MAX_RPC_IMAGE_BASE64_CHARS + 4)]],
    ids=["empty-list", "too-many", "empty-image", "too-long"],
)
@pytest.mark.parametrize("kind", ["prompt", "steer", "follow_up"])
def test_rejects_bad_image_lists(kind: str, images: list[str]) -> None:
    text_field = "prompt" if kind == "prompt" else "content"
    line = json.dumps({"type": kind, text_field: "look", "images": images})

    with pytest.raises(ValidationError):
        rpc_command_from_json(line)


def test_image_data_stays_out_of_repr() -> None:
    command = rpc_command_from_json(
        json.dumps({"type": "prompt", "prompt": "look", "images": ["c2VjcmV0LWJ5dGVz"]})
    )

    assert command.images == ("c2VjcmV0LWJ5dGVz",)
    assert "c2VjcmV0LWJ5dGVz" not in repr(command)
    assert "images" not in json.loads(SteerCommand(content="later").to_json_line())


@pytest.mark.parametrize("presentation", [None, "codemode_only", "direct_and_codemode"])
def test_codemode_presentation_round_trip(presentation: str | None) -> None:
    payload = {"type": "set_codemode", "id": "codemode", "setting": "automatic"}
    if presentation is not None:
        payload["presentation"] = presentation

    command = rpc_command_from_json(json.dumps(payload))

    assert isinstance(command, SetCodemodeCommand)
    assert command.presentation == presentation
    assert command.setting == "automatic"
    assert rpc_command_from_json(command.to_json_line()) == command


def test_codemode_rejects_invalid_presentation() -> None:
    with pytest.raises(ValidationError, match="presentation"):
        rpc_command_from_json(
            '{"type":"set_codemode","id":"codemode","setting":"always","presentation":"invalid"}'
        )


@pytest.mark.parametrize("value", ["/tmp/source.jsonl", "a" * 8, "A" * 32, "a" * 32 + "\n", 123])
def test_prompt_requires_full_saved_id(value: object) -> None:
    with pytest.raises(ValidationError, match="saved_session_id"):
        PromptCommand.model_validate({"prompt": "hello", "saved_session_id": value})


@pytest.mark.parametrize("command", ["steer", "follow_up"])
def test_queue_rejects_saved_id(command: str) -> None:
    with pytest.raises(ValidationError, match="saved_session_id"):
        RpcCommandAdapter.validate_python(
            {"type": command, "message": "hello", "saved_session_id": "a" * 32}
        )


def test_configure_command_serializes_effort_and_omits_when_unset() -> None:
    with_effort = ConfigureCommand(id="configure-1", effort="medium")

    line = with_effort.to_json_line()

    assert json.loads(line) == {
        "id": "configure-1",
        "type": "configure",
        "effort": "medium",
        "clear_effort": False,
        "persist_model_selection": False,
    }
    assert rpc_command_from_json(line) == with_effort

    without_effort = ConfigureCommand(id="configure-2", model="gpt-5.5")

    # clear_effort's default (False) must never be silently dropped the way
    # effort=None is -- it is the only signal the server has to distinguish
    # "leave effort untouched" from "explicitly reset effort."
    without_effort_payload = json.loads(without_effort.to_json_line())
    assert "effort" not in without_effort_payload
    assert without_effort_payload["clear_effort"] is False


@pytest.mark.parametrize(
    ("command", "expected"),
    [
        (GetTrustCommand(id="trust-get-1"), {}),
        (SetTrustCommand(id="trust-set-1", trusted=True), {"trusted": True}),
        (
            SetTrustCommand(id="trust-set-2", trusted=False, transient=True),
            {"trusted": False, "transient": True},
        ),
        (ForgetTrustCommand(id="trust-forget-1"), {}),
        (DeleteSessionCommand(id="del-1", session_id="session-1"), {"session_id": "session-1"}),
    ],
)
def test_trust_and_delete_session_commands_round_trip(
    command: RpcCommand,
    expected: dict[str, object],
) -> None:
    payload = json.loads(command.to_json_line())

    assert payload == {"id": command.id, "type": command.type, **expected}
    assert rpc_command_from_json(command.to_json_line()) == command


def test_delete_session_command_rejects_empty_and_oversized_session_id() -> None:
    with pytest.raises(ValidationError):
        DeleteSessionCommand(session_id="")
    with pytest.raises(ValidationError):
        DeleteSessionCommand(session_id="a" * 129)


def test_update_and_settings_commands_round_trip_and_validate() -> None:
    commands: list[RpcCommand] = [
        CheckUpdateCommand(id="upd-1"),
        InstallUpdateCommand(id="upd-2", target_version="0.2.0"),
        GetSettingsCommand(id="set-1"),
        UpdateSettingsCommand(
            id="set-2",
            protected_paths=(),
            retry=RpcRetrySettingsInput(
                max_retries=3, base_delay_seconds=0.5, max_delay_seconds=15.0
            ),
            mcp_tool_exposure="on_demand",
            openai_compatible=RpcOpenAICompatibleSettingsInput(
                provider_name="local-llm",
                base_url="http://127.0.0.1:8080/v1",
                default_model="qwen",
                requires_api_key=False,
            ),
            tui_images="kitty",
            tui_keybindings={"submit": ("enter",)},
            clear=("effort",),
        ),
    ]
    for cmd in commands:
        assert rpc_command_from_json(cmd.to_json_line()) == cmd

    for bad_payload in [
        {"type": "update_settings"},
        {"type": "update_settings", "clear": []},
        {"type": "update_settings", "clear": ["model", "model"]},
        {"type": "update_settings", "model": "gpt-5", "clear": ["model"]},
        {"type": "update_settings", "mcp_servers": {}},
        {"type": "update_settings", "session_dir": "/tmp"},
        {"type": "update_settings", "auth_path": "/tmp/auth.json"},
        {"type": "update_settings", "retry": {}},
        {
            "type": "update_settings",
            "retry": {"base_delay_seconds": 10.0, "max_delay_seconds": 1.0},
        },
        {"type": "update_settings", "codex_read_timeout_seconds": 0},
        {"type": "install_update", "target_version": ""},
    ]:
        with pytest.raises(ValidationError):
            RpcCommandAdapter.validate_python(bad_payload)
