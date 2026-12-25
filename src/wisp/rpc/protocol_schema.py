"""Generate deterministic schemas for the current live JSONL-RPC protocol."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import sys
import tarfile
from collections.abc import Mapping, Sequence
from copy import deepcopy
from datetime import UTC, datetime
from decimal import Decimal
from pathlib import Path
from types import UnionType
from typing import Annotated, TypeAlias, TypeVar, cast, get_args, get_origin

from pydantic import BaseModel, TypeAdapter

from wisp.events import KnownWispEventAdapter
from wisp.rpc.commands import RpcCommandAdapter
from wisp.rpc.protocol import (
    MAX_HANDSHAKE_FRAME_BYTES,
    MAX_LIVE_RPC_FRAME_BYTES,
    SUPPORTED_RPC_CAPABILITIES,
    RpcHandshakeRequest,
    RpcHandshakeResponseAdapter,
)

T = TypeVar("T")

JSON_SCHEMA_DIALECT = "https://json-schema.org/draft/2020-12/schema"
DEFAULT_SCHEMA_DIRECTORY = Path("schemas/live-rpc")

_CLIENT_HANDSHAKE_SCHEMA = "client-handshake.schema.json"
_SERVER_HANDSHAKE_SCHEMA = "server-handshake.schema.json"
_COMMAND_SCHEMA = "commands.schema.json"
_EVENT_SCHEMA = "events.schema.json"
_RUST_COMMAND_SCHEMA = "rust-commands.schema.json"
_RUST_EVENT_SCHEMA = "rust-events.schema.json"
_MANIFEST = "manifest.json"
_DECIMAL_STRING_PATTERN = (
    r"^(?:[+]?(?:\d+(?:\.\d*)?|\.\d+)|-0+(?:\.0*)?)(?:[eE][+-]?\d+)?(?![\s\S])"
)
JsonValue: TypeAlias = None | bool | int | float | str | list["JsonValue"] | dict[str, "JsonValue"]
JsonObject: TypeAlias = dict[str, JsonValue]


def generate_protocol_artifacts() -> dict[str, str]:
    """Return every generated protocol artifact keyed by relative filename."""

    client_handshake = _schema_for_model(
        TypeAdapter(RpcHandshakeRequest),
        title="RPC handshake request",
    )
    _harden_capability_schema(client_handshake)
    _require_root_property(client_handshake, "type")
    client_handshake["x-wisp-cross-field-invariants"] = [
        {
            "kind": "array-subset",
            "subset_property": "required_capabilities",
            "superset_property": "supported_capabilities",
        },
    ]

    server_handshake = _schema_for_model(
        RpcHandshakeResponseAdapter,
        title="RPC handshake response",
    )
    _harden_capability_schema(server_handshake)
    _require_discriminator_property(server_handshake, "type")

    commands = _schema_for_model(RpcCommandAdapter, title="Wisp typed-client RPC commands")
    _shape_command_output_schema(commands)
    commands["x-wisp-conformance-fixtures"] = _conformance_fixtures(
        RpcCommandAdapter,
        commands,
        _COMMAND_FIXTURE_VALUES,
        event_output=False,
    )

    events = _schema_for_model(KnownWispEventAdapter, title="Wisp current live event output")
    _shape_current_event_output_schema(events)
    _add_event_semantic_constraints(events)
    events["x-wisp-conformance-fixtures"] = _conformance_fixtures(
        KnownWispEventAdapter,
        events,
        _EVENT_FIXTURE_VALUES,
        event_output=True,
    )

    schemas = {
        _CLIENT_HANDSHAKE_SCHEMA: _serialize(client_handshake),
        _SERVER_HANDSHAKE_SCHEMA: _serialize(server_handshake),
        _COMMAND_SCHEMA: _serialize(commands),
        _EVENT_SCHEMA: _serialize(events),
        _RUST_COMMAND_SCHEMA: _serialize(_rust_type_projection(commands)),
        _RUST_EVENT_SCHEMA: _serialize(_rust_type_projection(events, discriminator_enums=True)),
    }
    schema_hashes: JsonObject = {
        filename: _sha256(content) for filename, content in schemas.items()
    }
    manifest: JsonObject = {
        "fixed_handshake_frame_bytes": MAX_HANDSHAKE_FRAME_BYTES,
        "maximum_application_frame_bytes": MAX_LIVE_RPC_FRAME_BYTES,
        "schema_dialect": JSON_SCHEMA_DIALECT,
        "schema_hashes": schema_hashes,
        "schemas": {
            "client_handshake": _CLIENT_HANDSHAKE_SCHEMA,
            "commands": _COMMAND_SCHEMA,
            "events": _EVENT_SCHEMA,
            "rust_commands": _RUST_COMMAND_SCHEMA,
            "rust_events": _RUST_EVENT_SCHEMA,
            "server_handshake": _SERVER_HANDSHAKE_SCHEMA,
        },
        "supported_capabilities": list(SUPPORTED_RPC_CAPABILITIES),
    }
    return {**schemas, _MANIFEST: _serialize(manifest)}


def write_protocol_artifacts(directory: Path = DEFAULT_SCHEMA_DIRECTORY) -> None:
    """Write the current generated artifacts."""

    directory.mkdir(parents=True, exist_ok=True)
    for filename, content in generate_protocol_artifacts().items():
        (directory / filename).write_text(content, encoding="utf-8")


def write_protocol_archive(destination: Path) -> None:
    """Write a deterministic release archive for the current protocol bundle."""

    artifacts = generate_protocol_artifacts()
    prefix = "wisp-live-rpc"
    destination.parent.mkdir(parents=True, exist_ok=True)
    with destination.open("wb") as raw_output:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw_output, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                for filename, content in artifacts.items():
                    payload = content.encode("utf-8")
                    info = tarfile.TarInfo(f"{prefix}/{filename}")
                    info.size = len(payload)
                    info.mode = 0o644
                    info.mtime = 0
                    archive.addfile(info, io.BytesIO(payload))


def stale_protocol_artifacts(directory: Path = DEFAULT_SCHEMA_DIRECTORY) -> tuple[str, ...]:
    """Return missing, stale, or obsolete generated artifact names in stable order."""

    expected_artifacts = generate_protocol_artifacts()
    stale: list[str] = []
    for filename, expected in expected_artifacts.items():
        path = directory / filename
        try:
            actual = path.read_text(encoding="utf-8")
        except (OSError, UnicodeError):
            stale.append(filename)
            continue
        if actual != expected:
            stale.append(filename)
    try:
        actual_names = {entry.name for entry in directory.iterdir()}
    except OSError:
        actual_names = set()
    stale.extend(sorted(actual_names.difference(expected_artifacts)))
    return tuple(stale)


def _shape_command_output_schema(schema: JsonObject) -> None:
    """Describe exactly what typed command ``to_json_line`` may emit."""

    _require_discriminator_property(schema, "type")
    models = _adapter_models(RpcCommandAdapter)
    definitions = _object_member(schema, "$defs")
    for name, model in models.items():
        raw_definition = definitions.get(name)
        if not isinstance(raw_definition, dict):
            continue
        definition = raw_definition
        properties = _object_member(definition, "properties")
        required: list[str] = []
        for field_name, field in model.model_fields.items():
            raw_property = properties.get(field_name)
            if not isinstance(raw_property, dict):
                continue
            property_schema = raw_property
            if field.default is None:
                _remove_null(property_schema)
                property_schema.pop("default", None)
            else:
                required.append(field_name)
        definition["required"] = [cast(JsonValue, value) for value in required]
        definition["additionalProperties"] = False
    _add_command_semantic_constraints(schema)


def _rust_type_projection(schema: JsonObject, *, discriminator_enums: bool = False) -> JsonObject:
    """Remove validation-only keywords unsupported by constructive Rust codegen."""

    projected = deepcopy(schema)

    def visit(value: JsonValue) -> None:
        if isinstance(value, dict):
            value.pop("x-wisp-cross-field-invariants", None)
            value.pop("x-wisp-conformance-fixtures", None)
            value.pop("if", None)
            value.pop("then", None)
            value.pop("else", None)
            value.pop("not", None)
            value.pop("uniqueItems", None)
            all_of = value.get("allOf")
            if isinstance(all_of, list):
                references: list[JsonValue] = [
                    member
                    for member in all_of
                    if isinstance(member, dict) and isinstance(member.get("$ref"), str)
                ]
                if references:
                    value["allOf"] = references
                else:
                    value.pop("allOf", None)
            for member in tuple(value.values()):
                visit(member)
        elif isinstance(value, list):
            for member in value:
                visit(member)

    visit(projected)
    definitions = projected.get("$defs")
    if isinstance(definitions, dict):
        for model_name, raw_definition in definitions.items():
            if not isinstance(raw_definition, dict):
                continue
            properties = raw_definition.get("properties")
            if not isinstance(properties, dict):
                continue
            for property_name, raw_property in properties.items():
                if isinstance(raw_property, dict):
                    raw_property["title"] = (
                        f"{model_name}{''.join(part.title() for part in property_name.split('_'))}"
                    )
        if discriminator_enums:
            discriminator = projected.get("discriminator")
            mapping = discriminator.get("mapping") if isinstance(discriminator, dict) else None
            if isinstance(mapping, dict):
                for ref in mapping.values():
                    if not isinstance(ref, str) or not ref.startswith("#/$defs/"):
                        continue
                    raw_definition = definitions.get(ref.removeprefix("#/$defs/"))
                    if not isinstance(raw_definition, dict):
                        continue
                    properties = raw_definition.get("properties")
                    if not isinstance(properties, dict):
                        continue
                    type_property = properties.get("type")
                    if isinstance(type_property, dict) and "const" in type_property:
                        const_value = type_property.pop("const")
                        type_property["enum"] = [const_value]
    return projected


_FIXTURE_TIMESTAMP = datetime(2026, 1, 2, 3, 4, 5, tzinfo=UTC)
_COMMAND_FIXTURE_VALUES: dict[str, dict[str, object]] = {
    "approval": {"call_id": "call-1", "approved": True},
    "get_permissions": {},
    "set_permissions": {"mode": "ask"},
    "revoke_command_rule": {"prefix": "cargo test"},
    "get_codemode": {},
    "set_codemode": {"setting": "always"},
    "get_subagents": {},
    "set_subagent_model": {"model": "fixture-model"},
    "set_subagents": {"enabled": True},
    "change_directory": {"path": "src"},
    "cancel": {"target_id": "command-1"},
    "cancel_process": {"process_id": "process-1"},
    "get_process_output": {"process_id": "process-1"},
    "get_processes": {},
    "background_tool_call": {"call_id": "call-1"},
    "clear_queue": {},
    "clone_session": {},
    "compact": {},
    "configure": {"provider": "fixture"},
    "follow_up": {"content": "follow up"},
    "fork_session": {"entry_id": "entry-1", "expected_active_leaf_id": "entry-2"},
    "begin_device_code": {"provider": "openai-codex"},
    "disconnect_provider": {"provider": "fixture"},
    "get_commands": {},
    "get_connection_catalog": {},
    "get_mcp_status": {},
    "add_mcp_server": {
        "name": "fixture",
        "command": "fixture-server",
        "args": ["--stdio"],
        "env": {"FIXTURE_TOKEN": "<redacted>"},
        "env_from": ["FIXTURE_HOME"],
    },
    "remove_mcp_server": {"name": "fixture"},
    "set_mcp_server_enabled": {
        "name": "fixture",
        "enabled": True,
        "expected": {
            "command": "fixture-server",
            "args": ["--stdio"],
            "url": None,
            "env_names": ["FIXTURE_TOKEN"],
            "env_from": ["FIXTURE_HOME"],
        },
    },
    "mark_mcp_tools_read_only": {"name": "fixture", "tool_names": ["mcp__fixture__search"]},
    "preview_mcp_snippet": {"snippet": "<redacted>"},
    "reconnect_mcp": {},
    "reload": {},
    "run_shell": {"command": "git status"},
    "login_mcp_server": {"name": "fixture"},
    "logout_mcp_server": {"name": "fixture"},
    "get_model_catalog": {},
    "get_messages": {},
    "get_queue_state": {},
    "get_session_stats": {},
    "get_session_tree": {"view": "prompts"},
    "get_sessions": {},
    "get_skills": {},
    "get_plugins": {},
    "add_plugin_marketplace": {
        "source": "owner/marketplace",
        "name": "marketplace",
        "ref": "main",
    },
    "remove_plugin_marketplace": {"name": "marketplace", "force": False},
    "update_plugin_marketplace": {"name": "marketplace"},
    "install_plugin": {"spec": "plugin@marketplace"},
    "uninstall_plugin": {"spec": "plugin@marketplace", "purge_data": False},
    "set_plugin_enabled": {"spec": "plugin@marketplace", "enabled": True},
    "update_plugin": {"spec": "plugin@marketplace"},
    "set_plugin_mcp_server_approved": {
        "spec": "plugin@marketplace",
        "server_name": "fixture-mcp",
        "approved": True,
        "expected": {
            "command": "fixture-server",
            "args": ("--stdio",),
            "url": None,
            "env_names": ("FIXTURE_TOKEN",),
            "env_from": (),
        },
    },
    "get_project_files": {"directory": "src"},
    "get_git_diff": {},
    "get_state": {},
    "init": {},
    "navigate_session_tree": {"entry_id": "entry-1"},
    "new_session": {},
    "pop_queue": {"kind": "steering"},
    "prompt": {"prompt": "fixture, 世界"},
    "select_session": {"session_id": "session-1"},
    "set_queue_mode": {"kind": "steering", "mode": "one_at_a_time"},
    "set_session_name": {"name": "Fixture"},
    "shutdown": {},
    "steer": {"content": "steer"},
    "store_api_key": {"provider": "fixture", "api_key": "<redacted>"},
    "trust": {"request_id": "trust-1", "trusted": True},
    "get_trust": {},
    "set_trust": {"trusted": True},
    "forget_trust": {},
    "delete_session": {"session_id": "session-1"},
    "check_update": {},
    "install_update": {"target_version": "0.2.0"},
    "get_settings": {},
    "update_settings": {"web_search": True},
    "unrevert_session_tree": {},
}
_CONTEXT_ESTIMATE = {
    "system_tokens": 0,
    "message_tokens": 0,
    "tool_schema_tokens": 0,
    "total_tokens": 0,
}
_CONTEXT_BUDGET = {"estimate": _CONTEXT_ESTIMATE, "reserve_tokens": 0}
_TOKEN_USAGE = {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0}
_SESSION_STATS = {
    "entry_count": 0,
    "active_message_count": 0,
    "compaction_count": 0,
    "usage_record_count": 0,
    "usage": _TOKEN_USAGE,
    "context": _CONTEXT_BUDGET,
    "context_breakdown": {
        "sources": [
            {
                "source": "mcp_tools",
                "tokens": 1,
                "count": 1,
                "children": [{"label": "github", "tokens": 1, "count": 1}],
            }
        ],
        "turns": [{"turn": 1, "tokens": 1}],
        "largest": [{"label": "bash output", "tokens": 1, "turn": 1}],
    },
}
_RPC_STATE = {
    "provider": "fixture",
    "auto_compaction_enabled": False,
    "steering_mode": "one_at_a_time",
    "follow_up_mode": "one_at_a_time",
    "pending_steering_count": 0,
    "pending_follow_up_count": 0,
    "background_processes": [
        {"process_id": "process-1", "command": "make test", "started_at_ms": 1_700_000_000_000}
    ],
}
_RPC_PROCESS = {
    "process_id": "process-1",
    "command": "npm run dev",
    "state": "running",
    "started_at_ms": 1_700_000_000_000,
}
_EVENT_FIXTURE_VALUES: dict[str, dict[str, object]] = {
    "agent.completed": {"session_id": "session-1", "turns": 1, "outcome": "completed"},
    "agent.started": {"session_id": "session-1"},
    "compaction.completed": {
        "session_id": "session-1",
        "outcome": "completed",
        "replaced_entry_count": 0,
        "retained_entry_count": 0,
    },
    "compaction.started": {"session_id": "session-1", "source_entry_count": 0},
    "context.estimated": {"turn": 1, "provider": "fixture", "budget": _CONTEXT_BUDGET},
    "context.overflow": {"turn": 1, "provider": "fixture", "message": "overflow"},
    "context.pressure": {
        "turn": 1,
        "provider": "fixture",
        "context_window": 2,
        "observed_tokens": 1,
        "remaining_tokens": 1,
        "pressure_ratio": 0.5,
    },
    "error": {"message": "fixture error"},
    "message.completed": {"turn": 1, "content": "fixture", "finish_reason": "stop"},
    "message.delta": {"turn": 1, "delta": "fixture"},
    "message.started": {"turn": 1},
    "model.provider_auto_switched": {
        "command_id": "command-1",
        "provider": "fixture",
        "model": "fixture-model",
    },
    "project.config.applied": {"provider": "fixture", "auth_path": Path("fixture.jsonl")},
    "provider.retrying": {
        "turn": 1,
        "provider": "fixture",
        "attempt": 1,
        "max_attempts": 1,
        "delay_seconds": 0.5,
        "reason": "network",
    },
    "queue.items.removed": {"command_id": "command-1", "operation": "clear"},
    "queue.message.injected": {"kind": "steering", "content": "fixture"},
    "queue.updated": {},
    "rpc.command.finished": {"command_id": "command-1", "command_type": "prompt", "ok": True},
    "rpc.command.started": {"command_id": "command-1", "command_type": "prompt"},
    "rpc.commands": {"command_id": "command-1"},
    "rpc.connection_catalog": {
        "command_id": "command-1",
        "catalog": {
            "providers": (
                {
                    "id": "fixture",
                    "label": "Fixture",
                    "methods": (
                        {
                            "provider": "fixture",
                            "label": "Fixture API key",
                            "kind": "api_key",
                            "source": "missing",
                            "environment_variable": "FIXTURE_API_KEY",
                            "has_stored_credential": False,
                        },
                    ),
                },
            ),
        },
    },
    "rpc.device_code": {
        "command_id": "command-1",
        "provider": "openai-codex",
        "verification_uri": "https://example.test/device",
        "user_code": "ABCD-1234",
    },
    "rpc.device_code.progress": {
        "command_id": "command-1",
        "provider": "openai-codex",
        "attempt": 1,
    },
    "mcp.status.updated": {"status": {"servers": ()}},
    "rpc.mcp": {
        "command_id": "command-1",
        "status": {
            "servers": (
                {
                    "name": "fixture",
                    "status": "connected",
                    "tool_names": (
                        "mcp__fixture__search",
                        "mcp__fixture__list",
                        "mcp__fixture__delete",
                    ),
                    "read_only_tool_names": ("mcp__fixture__search",),
                    "read_only_hint_tool_names": ("mcp__fixture__list",),
                },
            )
        },
    },
    "rpc.mcp.login": {
        "command_id": "command-1",
        "name": "fixture",
        "authorization_url": "https://auth.example.test/authorize",
    },
    "rpc.mcp.preview": {
        "command_id": "command-1",
        "servers": (
            {
                "name": "fixture",
                "launch": {
                    "command": "fixture-server",
                    "args": ("--stdio",),
                    "url": None,
                    "env_names": ("FIXTURE_TOKEN",),
                    "env_from": (),
                },
            },
        ),
    },
    "rpc.model_catalog": {
        "command_id": "command-1",
        "catalog": {
            "selection": {
                "provider": "fixture",
                "model": "fixture-model",
                "effective_model": "fixture-model",
                "catalog_model": "fixture-model",
                "effort": "high",
            },
            "providers": (
                {
                    "name": "fixture",
                    "display_name": "Fixture",
                    "default_model": "fixture-model",
                    "available": True,
                    "models": (
                        {
                            "id": "fixture-model",
                            "lifecycle": "stable",
                            "effort_levels": ("low", "high"),
                            "default_effort": "high",
                        },
                    ),
                },
            ),
        },
    },
    "rpc.messages": {"command_id": "command-1"},
    "rpc.session.cloned": {
        "command_id": "command-1",
        "source_session_id": "source-session",
        "source_session_path": Path("source.jsonl"),
        "session_id": "target-session",
        "session_path": Path("target.jsonl"),
        "active_leaf_id": "entry-1",
        "entry_count": 1,
    },
    "rpc.session.forked": {
        "command_id": "command-1",
        "source_session_id": "source-session",
        "source_session_path": Path("source.jsonl"),
        "session_id": "target-session",
        "session_path": Path("target.jsonl"),
        "entry_count": 0,
        "selected_entry_id": "entry-1",
        "selected_prompt": "fixture",
    },
    "rpc.session.name_changed": {
        "command_id": "command-1",
        "session_id": "session-1",
        "session_path": Path("fixture.jsonl"),
        "entry_count": 0,
    },
    "rpc.session.deleted": {
        "command_id": "command-1",
        "session_id": "session-1",
        "session_path": Path("fixture.jsonl"),
    },
    "rpc.session.selected": {
        "command_id": "command-1",
        "session_id": "session-1",
        "session_path": Path("fixture.jsonl"),
        "entry_count": 0,
    },
    "rpc.session.tree": {"command_id": "command-1", "total_node_count": 0},
    "rpc.session.tree.navigated": {
        "command_id": "command-1",
        "session_id": "session-1",
        "session_path": Path("fixture.jsonl"),
        "selected_entry_id": "entry-1",
        "previous_active_leaf_id": None,
        "active_leaf_id": "entry-1",
        "changed": True,
        "entry_count": 1,
    },
    "rpc.session.tree.unreverted": {
        "command_id": "command-1",
        "session_id": "session-1",
        "session_path": Path("fixture.jsonl"),
        "source_transition_id": "transition-1",
        "previous_active_leaf_id": "entry-1",
        "active_leaf_id": "entry-2",
        "entry_count": 1,
    },
    "rpc.sessions": {"command_id": "command-1"},
    "rpc.skills": {"command_id": "command-1", "catalog": {}},
    "rpc.plugins": {
        "command_id": "command-1",
        "snapshot": {
            "marketplaces": (
                {
                    "name": "fixture-marketplace",
                    "source_kind": "github",
                    "source": "owner/fixture-marketplace",
                    "ref": "main",
                    "commit_sha": "0123456789abcdef0123456789abcdef01234567",
                    "plugin_count": 1,
                    "plugins": (
                        {
                            "name": "fixture-plugin",
                            "description": "Fixture plugin description",
                            "version": "1.0.0",
                        },
                    ),
                    "updated_at": "2026-12-01T00:00:00Z",
                    "diagnostics": (
                        {
                            "code": "fallback-manifest",
                            "severity": "warning",
                            "message": "Using fallback marketplace manifest",
                            "path": ".agents/plugins/marketplace.json",
                        },
                    ),
                    "scope": "user",
                },
            ),
            "plugins": (
                {
                    "plugin_id": "fixture-plugin@fixture-marketplace",
                    "name": "fixture-plugin",
                    "marketplace": "fixture-marketplace",
                    "version": "1.0.0",
                    "description": "Fixture plugin description",
                    "enabled": True,
                    "commit_sha": "0123456789abcdef0123456789abcdef01234567",
                    "skill_names": ("fixture-plugin:review",),
                    "command_names": ("fixture-plugin:lint",),
                    "mcp_server_names": ("fixture-mcp",),
                    "mcp_servers": (
                        {
                            "name": "fixture-mcp",
                            "approved": False,
                            "launch": {
                                "command": "fixture-server",
                                "args": ("--stdio",),
                                "url": None,
                                "env_names": ("FIXTURE_TOKEN",),
                                "env_from": (),
                            },
                            "error": None,
                        },
                    ),
                    "unsupported_hooks": ("hooks/hooks.json",),
                    "unsupported_agents": (),
                    "unsupported_lsp": (),
                    "diagnostics": (
                        {
                            "code": "unsupported-hooks",
                            "severity": "warning",
                            "message": "Hooks are not executed by Wisp",
                            "path": "hooks/hooks.json",
                        },
                    ),
                    "scope": "user",
                },
            ),
            "project_trusted": True,
            "pending_marketplaces": (
                {
                    "name": "project-remote",
                    "source_kind": "github",
                    "source": "owner/project-remote",
                    "ref": "main",
                    "source_file": ".wisp/settings.json",
                    "requires_confirmation": True,
                },
            ),
            "pending_plugins": (
                {
                    "plugin_id": "remote-plugin@project-remote",
                    "name": "remote-plugin",
                    "marketplace": "project-remote",
                    "marketplace_registered": False,
                    "marketplace_source_kind": "github",
                    "marketplace_source": "owner/project-remote",
                    "marketplace_ref": "main",
                    "requires_confirmation": True,
                    "source_file": ".wisp/settings.json",
                },
            ),
            "project_diagnostics": (
                {
                    "code": "invalid-project-settings",
                    "severity": "warning",
                    "message": "Ignored malformed project plugin entry",
                    "path": ".claude/settings.json",
                },
            ),
        },
    },
    "plugins.catalog.updated": {
        "snapshot": {
            "marketplaces": (),
            "plugins": (),
            "project_trusted": False,
            "pending_marketplaces": (),
            "pending_plugins": (),
            "project_diagnostics": (),
        }
    },
    "rpc.trust": {
        "command_id": "command-1",
        "trust": {
            "project_path": Path("/project"),
            "trusted": True,
        },
    },
    "rpc.shell.completed": {
        "command_id": "command-1",
        "command": "git status",
        "exit_code": 0,
        "output": "Command exited with code 0\nOn branch main",
        "stdout": "On branch main",
        "stderr": "",
        "duration_ms": 12,
    },
    "rpc.shell.progress": {
        "command_id": "command-1",
        "stdout_tail": "On branch main\n",
        "stderr_tail": "",
        "stdout_bytes": 15,
        "stderr_bytes": 0,
        "elapsed_ms": 200,
    },
    "rpc.git_diff": {
        "command_id": "diff-1",
        "generation": 1,
        "head": "abc123",
        "files": [
            {
                "path": "src/example.py",
                "kind": "file",
                "status": "modified",
                "before": "old\n",
                "after": "new\n",
                "notice": "",
                "edits": [{"call_id": "call-1", "entry_id": "entry-1", "tool": "edit"}],
            }
        ],
        "truncated": False,
    },
    "rpc.project_files": {
        "command_id": "command-1",
        "generation": 1,
        "entries": [{"path": "src/example.py", "kind": "file"}],
        "truncated": False,
        "directory": "src",
    },
    "project_files.invalidated": {"generation": 2},
    "rpc.state": {"command_id": "command-1", "state": _RPC_STATE},
    "rpc.startup.history_preview": {"lines": ("First line", "Second line, 世界")},
    "rpc.settings.reloaded": {
        "command_id": "reload-1",
        "state": {
            "provider": "fixture",
            "model": "fixture-model",
            "effort": None,
            "auto_compaction_enabled": True,
            "web_search": False,
            "steering_mode": "one_at_a_time",
            "follow_up_mode": "one_at_a_time",
            "pending_steering_count": 0,
            "pending_follow_up_count": 0,
        },
        "applied": ("web_search",),
        "restart_required": ("mcp_servers",),
    },
    "rpc.settings": {
        "command_id": "settings-1",
        "settings": {
            "settings_path": Path("/home/user/.wisp/settings.json"),
            "user_only_fields": ("protected_paths", "web_search"),
            "user": {
                "provider": "fixture",
                "tui_keybindings": {"submit": ("enter",)},
            },
            "effective": {
                "provider": "fixture",
                "session_dir": "/home/user/.wisp/sessions",
                "auth_path": "/home/user/.wisp/auth.json",
                "protected_paths": (".env",),
                "retry": {
                    "max_retries": 2,
                    "base_delay_seconds": 0.5,
                    "max_delay_seconds": 30.0,
                },
                "codex_read_timeout_seconds": 300.0,
                "context_reserve_tokens": 16_384,
                "auto_compaction_enabled": True,
                "web_search": False,
                "tui_keybindings": {"submit": ("enter",)},
            },
            "overrides": ({"field": "provider", "source": "env"},),
            "applied": ("web_search",),
            "restart_required": (),
        },
    },
    "rpc.update.status": {
        "command_id": "update-1",
        "update": {
            "current_version": "0.1.0",
            "latest_version": "0.2.0",
            "update_available": True,
            "can_install": True,
            "update_command": "wisp update",
        },
    },
    "rpc.update.installed": {
        "command_id": "update-2",
        "previous_version": "0.1.0",
        "installed_version": "0.2.0",
        "restart_required": True,
    },
    "rpc.processes": {"command_id": "command-1", "processes": (_RPC_PROCESS,)},
    "rpc.process_output": {
        "command_id": "command-1",
        "process": _RPC_PROCESS,
        "chunks": (
            {"stream": "stdout", "text": "ready on :5173\n"},
            {"stream": "stderr", "text": "warning: unused import\n"},
        ),
        "omitted_bytes": 0,
    },
    "rpc.workspace": {
        "cwd": Path("/workspace"),
        "git_branch": "main",
        "session_images_dir": Path("/sessions/images"),
    },
    "rpc.permissions": {"command_id": "command-1", "permissions": {"mode": "ask"}},
    "rpc.codemode": {
        "command_id": "command-1",
        "codemode": {
            "setting": "automatic",
            "available": True,
            "offered": False,
            "mcp_tools": 12,
            "scriptable_mcp_tools": 0,
        },
    },
    "rpc.subagents": {
        "command_id": "command-1",
        "subagents": {
            "enabled": True,
            "offered": True,
            "kinds": ({"name": "fresh", "instructions": "fixture"},),
        },
    },
    "session.directory_changed": {
        "session_id": "session-1",
        "previous_cwd": Path("/project"),
        "cwd": Path("/project/src"),
    },
    "session.saved": {"session_id": "session-1", "path": Path("fixture.jsonl")},
    "session.stats": {"command_id": "command-1", "stats": _SESSION_STATS},
    "skill.catalog.updated": {"catalog": {}},
    "skill.invoked": {
        "session_id": "session-1",
        "message_entry_id": "entry-1",
        "invocation": {
            "name": "fixture",
            "original_content": "$fixture request",
            "request": "request",
            "content_sha256": "0" * 64,
        },
        "provider_content": "fixture",
    },
    "tool.approval.requested": {
        "call_id": "call-1",
        "name": "read",
        "arguments": {},
        "safety": "read",
    },
    "tool.approval.resolved": {"call_id": "call-1", "name": "read", "approved": True},
    "tool.approval.reviewed": {
        "call_id": "call-1",
        "name": "bash",
        "verdict": "ask",
        "reason": "Human approval required for this command.",
    },
    "tool.call": {"call_id": "call-1", "name": "read", "arguments": {}},
    "tool.execution.ended": {"call_id": "call-1", "name": "read", "output": "", "is_error": False},
    "tool.execution.progress": {
        "call_id": "call-1",
        "name": "bash",
        "sequence": 1,
        "elapsed_ms": 500,
        "stdout_tail": "fixture",
        "stderr_tail": "",
        "stdout_bytes": 7,
        "stderr_bytes": 0,
    },
    "tool.execution.started": {"call_id": "call-1", "name": "read", "arguments": {}},
    "tool.nested.ended": {
        "parent_call_id": "call-1",
        "call": {
            "call_id": "nested-1",
            "name": "read",
            "arguments": {"path": "fixture.txt"},
            "started_at": _FIXTURE_TIMESTAMP,
            "duration_ms": 5,
        },
    },
    "tool.nested.started": {
        "parent_call_id": "call-1",
        "call_id": "nested-1",
        "name": "read",
        "arguments": {"path": "fixture.txt"},
    },
    "tool.result": {"call_id": "call-1", "name": "read", "output": "", "is_error": False},
    "process.ended": {
        "process_id": "process-1",
        "command": "make test",
        "state": "completed",
        "duration_ms": 1200,
    },
    "trust.requested": {"request_id": "trust-1", "project_path": Path("fixture.jsonl")},
    "trust.resolved": {
        "request_id": "trust-1",
        "project_path": Path("fixture.jsonl"),
        "trusted": True,
    },
    "turn.completed": {"turn": 1, "outcome": "completed", "finish_reason": "stop"},
    "turn.started": {"turn": 1},
    "warning": {"message": "fixture warning"},
    "web.search": {
        "turn": 1,
        "provider": "fixture",
        "query": "fixture",
        "sources": ({"url": "https://example.test/", "title": "Fixture"},),
    },
}


def _conformance_fixtures(
    adapter: TypeAdapter[T],
    schema: JsonObject,
    values: Mapping[str, Mapping[str, object]],
    *,
    event_output: bool,
) -> JsonObject:
    mapping = _discriminator_mapping(schema)
    if set(values) != set(mapping):
        missing = sorted(set(mapping).difference(values))
        extra = sorted(set(values).difference(mapping))
        raise RuntimeError(f"protocol fixture coverage mismatch: missing={missing}, extra={extra}")
    models = _adapter_models(adapter)
    fixtures: JsonObject = {}
    for discriminator in sorted(mapping):
        model_name = mapping[discriminator].removeprefix("#/$defs/")
        model = models[model_name]
        payload_values = dict(values[discriminator])
        if event_output:
            payload_values["timestamp"] = _FIXTURE_TIMESTAMP
        instance = model.model_validate(payload_values)
        serialized = instance.model_dump_json(exclude_none=not event_output)
        payload = json.loads(serialized)
        if not isinstance(payload, dict) or payload.get("type") != discriminator:
            raise RuntimeError(f"invalid generated fixture for {discriminator}")
        fixtures[discriminator] = cast(JsonValue, payload)
    return fixtures


def _harden_capability_schema(schema: JsonObject) -> None:
    definitions = schema.get("$defs")
    if not isinstance(definitions, dict):
        return
    capability = definitions.get("RpcCapability")
    if isinstance(capability, dict):
        capability["pattern"] = r"^[a-z][a-z0-9]*(?:[._-][a-z0-9]+)*(?![\s\S])"


def _shape_current_event_output_schema(schema: JsonObject) -> None:
    """Project readable historical models into the exact current emitted shape."""

    models = _adapter_models(KnownWispEventAdapter)
    definitions = _object_member(schema, "$defs")
    for name, model in models.items():
        raw_definition = definitions.get(name)
        if not isinstance(raw_definition, dict):
            continue
        definition = raw_definition
        raw_properties = definition.get("properties")
        if not isinstance(raw_properties, dict):
            continue
        properties = raw_properties
        for field_name, field in model.model_fields.items():
            if field.exclude is True:
                properties.pop(field_name, None)
                continue
            raw_property = properties.get(field_name)
            if isinstance(raw_property, dict) and _contains_type(field.annotation, Decimal):
                _remove_number(raw_property)
        definition["required"] = [cast(JsonValue, name) for name in properties]
        definition["additionalProperties"] = False


def _add_command_semantic_constraints(schema: JsonObject) -> None:
    definitions = _object_member(schema, "$defs")

    project_files = _named_definition(definitions, "GetProjectFilesCommand")
    project_files["allOf"] = [
        {
            "if": {"properties": {"progressive": {"const": True}}, "required": ["progressive"]},
            "then": {"not": {"required": ["directory"]}},
        }
    ]

    messages = _named_definition(definitions, "GetMessagesCommand")
    message_properties = _object_member(messages, "properties")
    entry_ids = _object_member(message_properties, "entry_ids")
    entry_ids_array = _single_non_null_variant(entry_ids)
    entry_ids_array["uniqueItems"] = True
    items = _object_member(entry_ids_array, "items")
    items["minLength"] = 1
    messages["allOf"] = cast(
        JsonValue,
        [
            {"not": {"required": ["before_entry_id", "after_entry_id"]}},
            {
                "if": {
                    "properties": {"stream_older": {"const": True}},
                    "required": ["stream_older"],
                },
                "then": {
                    "properties": {"complete_structure": {"const": True}},
                    "required": ["session_id", "before_entry_id", "complete_structure"],
                },
            },
            {
                "if": {"required": ["entry_ids"]},
                "then": {
                    "not": {
                        "anyOf": [
                            {"required": ["before_entry_id"]},
                            {"required": ["after_entry_id"]},
                        ]
                    }
                },
            },
            {
                "if": {
                    "properties": {"full_content": {"const": True}},
                    "required": ["full_content"],
                },
                "then": {
                    "properties": {"entry_ids": {"maxItems": 1, "minItems": 1}},
                    "required": ["entry_ids"],
                },
            },
        ],
    )

    configure = _named_definition(definitions, "ConfigureCommand")
    configure["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {
                    "properties": {"persist_model_selection": {"const": True}},
                    "required": ["persist_model_selection"],
                },
                "then": {
                    "anyOf": [
                        {"required": ["provider"]},
                        {"required": ["model"]},
                        {"required": ["effort"]},
                        {
                            "properties": {"clear_effort": {"const": True}},
                            "required": ["clear_effort"],
                        },
                    ]
                },
            },
            {
                "anyOf": [
                    {"required": ["provider"]},
                    {"required": ["model"]},
                    {"required": ["effort"]},
                    {"required": ["auto_compaction_enabled"]},
                    {"required": ["web_search"]},
                    {"required": ["mode"]},
                    {
                        "properties": {"clear_effort": {"const": True}},
                        "required": ["clear_effort"],
                    },
                ]
            },
            {
                "not": {
                    "properties": {"clear_effort": {"const": True}},
                    "required": ["clear_effort", "effort"],
                }
            },
        ],
    )

    approval = _named_definition(definitions, "ApprovalCommand")
    approval["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {
                    "properties": {"approved": {"const": False}},
                    "required": ["approved"],
                },
                "then": {"not": {"required": ["scope"]}},
            }
        ],
    )

    retry_input = _named_definition(definitions, "RpcRetrySettingsInput")
    retry_input["allOf"] = cast(
        JsonValue,
        [
            {
                "anyOf": [
                    {"required": ["max_retries"]},
                    {"required": ["base_delay_seconds"]},
                    {"required": ["max_delay_seconds"]},
                ]
            }
        ],
    )

    update_settings = _named_definition(definitions, "UpdateSettingsCommand")
    update_settings_properties = _object_member(update_settings, "properties")
    clear_schema = _object_member(update_settings_properties, "clear")
    clear_array = _single_non_null_variant(clear_schema)
    clear_array["uniqueItems"] = True
    update_settings["allOf"] = cast(
        JsonValue,
        [
            {
                "anyOf": [
                    {"required": ["provider"]},
                    {"required": ["model"]},
                    {"required": ["effort"]},
                    {"required": ["protected_paths"]},
                    {"required": ["retry"]},
                    {"required": ["codex_read_timeout_seconds"]},
                    {"required": ["context_reserve_tokens"]},
                    {"required": ["auto_compaction_enabled"]},
                    {"required": ["web_search"]},
                    {"required": ["wake_on_process_exit"]},
                    {"required": ["codemode"]},
                    {"required": ["codemode_presentation"]},
                    {"required": ["subagents"]},
                    {"required": ["subagent_model"]},
                    {"required": ["mcp_tool_exposure"]},
                    {"required": ["openai_compatible"]},
                    {"required": ["tui_images"]},
                    {"required": ["tui_keybindings"]},
                    {"required": ["clear"]},
                ]
            }
        ],
    )


def _add_event_semantic_constraints(schema: JsonObject) -> None:
    definitions = _object_member(schema, "$defs")

    project_files = _named_definition(definitions, "RpcProjectFilesReported")
    project_files["allOf"] = [
        {
            "if": {"properties": {"in_progress": {"const": True}}, "required": ["in_progress"]},
            "then": {"properties": {"directory": {"type": "null"}}},
        }
    ]
    context_budget = _named_definition(definitions, "ContextBudget")
    context_properties = _object_member(context_budget, "properties")
    effective_tokens = _object_member(context_properties, "effective_tokens")
    _remove_null(effective_tokens)
    effective_tokens.pop("default", None)
    context_budget["allOf"] = cast(
        JsonValue,
        [
            {
                "not": {
                    "properties": {
                        "accounting_method": {"const": "fully_estimated"},
                        "observed_is_current": {"const": True},
                        "observed_tokens": {"not": {"type": "null"}},
                    }
                }
            }
        ],
    )

    command_descriptor = _named_definition(definitions, "RpcCommandDescriptor")
    command_properties = _object_member(command_descriptor, "properties")
    slash_aliases = _object_member(command_properties, "slash_aliases")
    slash_alias_items = _object_member(slash_aliases, "items")
    slash_alias_items["pattern"] = r"^[/:]"
    command_descriptor["x-wisp-cross-field-invariants"] = cast(
        JsonValue,
        [
            {
                "kind": "value-equals-prefixed-property",
                "prefix": "/",
                "source_property": "name",
                "value_property": "slash_command",
            }
        ],
    )

    usage_cost = _named_definition(definitions, "UsageCost")
    usage_cost["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {
                    "properties": {"estimated_usd": {"type": "null"}},
                    "required": ["estimated_usd"],
                },
                "then": {"properties": {"unavailable_reason": {"not": {"type": "null"}}}},
                "else": {
                    "properties": {
                        "billable": {"not": {"type": "null"}},
                        "rates": {"not": {"type": "null"}},
                        "unavailable_reason": {"type": "null"},
                    }
                },
            }
        ],
    )
    for name in ("ToolExecutionEnded", "ToolResultReady"):
        tool_result = _named_definition(definitions, name)
        tool_result["allOf"] = cast(
            JsonValue,
            [
                {
                    "if": {"properties": {"is_error": {"const": False}}},
                    "then": {
                        "properties": {
                            "failure_code": {"type": "null"},
                            "retryable": {"const": False},
                            "recovery_hint": {"type": "null"},
                        }
                    },
                },
                {
                    "if": {"properties": {"failure_code": {"type": "null"}}},
                    "then": {
                        "properties": {
                            "retryable": {"const": False},
                            "recovery_hint": {"type": "null"},
                        }
                    },
                },
            ],
        )

    messages = _named_definition(definitions, "RpcMessagesReported")
    messages["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"truncated": {"const": False}}},
                "then": {
                    "properties": {
                        "next_before_entry_id": {"type": "null"},
                        "next_after_entry_id": {"type": "null"},
                    }
                },
            },
            {
                "not": {
                    "properties": {
                        "next_before_entry_id": {"not": {"type": "null"}},
                        "next_after_entry_id": {"not": {"type": "null"}},
                    }
                }
            },
        ],
    )

    mcp_server = _named_definition(definitions, "RpcMcpServerSnapshot")
    mcp_server["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"status": {"const": "unavailable"}}},
                "then": {"properties": {"error": {"not": {"type": "null"}}}},
                "else": {"properties": {"error": {"type": "null"}}},
            }
        ],
    )

    session_tree_node = _named_definition(definitions, "RpcSessionTreeNode")
    session_tree_node["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"kind": {"const": "message"}}},
                "then": {"properties": {"role": {"not": {"type": "null"}}}},
                "else": {"properties": {"role": {"type": "null"}}},
            }
        ],
    )

    message_snapshot = _named_definition(definitions, "RpcMessageSnapshot")
    message_snapshot["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"role": {"not": {"const": "tool"}}}},
                "then": {"properties": {"tool_result": {"type": "null"}}},
            }
        ],
    )

    sessions = _named_definition(definitions, "RpcSessionsReported")
    # Catalog discovery is additive within v9. Older reports omit these fields;
    # the current emitter also omits absent cursors rather than emitting null.
    sessions["required"] = [
        name
        for name in cast(list[JsonValue], sessions["required"])
        if name not in ("query", "next_cursor", "previous_cursor")
    ]
    sessions["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"selected_session_id": {"type": "null"}}},
                "then": {"properties": {"selected_session_path": {"type": "null"}}},
                "else": {"properties": {"selected_session_path": {"not": {"type": "null"}}}},
            }
        ],
    )

    session_tree = _named_definition(definitions, "RpcSessionTreeReported")
    session_tree["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"session_id": {"type": "null"}}},
                "then": {
                    "properties": {
                        "session_path": {"type": "null"},
                        "active_leaf_id": {"type": "null"},
                        "total_node_count": {"const": 0},
                        "nodes": {"maxItems": 0},
                        "truncated": {"const": False},
                    }
                },
                "else": {"properties": {"session_path": {"not": {"type": "null"}}}},
            },
            {
                "if": {"properties": {"truncated": {"const": True}}},
                "then": {
                    "properties": {
                        "next_after_entry_id": {"not": {"type": "null"}},
                        "nodes": {"minItems": 1},
                    }
                },
                "else": {"properties": {"next_after_entry_id": {"type": "null"}}},
            },
        ],
    )
    session_tree["x-wisp-cross-field-invariants"] = cast(
        JsonValue,
        [
            {
                "kind": "array-length-at-most-property",
                "array_property": "nodes",
                "maximum_property": "total_node_count",
            },
            {
                "kind": "array-item-property-unique",
                "array_property": "nodes",
                "item_property": "entry_id",
            },
            {
                "kind": "value-equals-last-array-item-property",
                "array_property": "nodes",
                "item_property": "entry_id",
                "value_property": "next_after_entry_id",
                "when_property": "truncated",
            },
        ],
    )

    compaction_started = _named_definition(definitions, "CompactionStarted")
    compaction_started["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"reason": {"const": "manual"}}},
                "then": {"properties": {"trigger_budget": {"type": "null"}}},
                "else": {"properties": {"trigger_budget": {"not": {"type": "null"}}}},
            }
        ],
    )

    compaction_completed = _named_definition(definitions, "CompactionCompleted")
    compaction_completed["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"reason": {"const": "overflow"}}},
                "then": {
                    "if": {"properties": {"outcome": {"const": "completed"}}},
                    "then": {
                        "if": {"properties": {"will_retry": {"const": False}}},
                        "then": {"properties": {"error": {"type": "string", "pattern": r"\S"}}},
                    },
                    "else": {"properties": {"will_retry": {"const": False}}},
                },
                "else": {"properties": {"will_retry": {"const": False}}},
            }
        ],
    )

    queue_items_removed = _named_definition(definitions, "QueueItemsRemoved")
    queue_items_removed["allOf"] = cast(
        JsonValue,
        [
            {
                "if": {"properties": {"operation": {"const": "pop"}}},
                "then": {
                    "properties": {
                        "kind": {"not": {"type": "null"}},
                        "steering": {"maxItems": 1},
                        "follow_up": {"maxItems": 1},
                        "steering_images": {"maxItems": 1},
                        "follow_up_images": {"maxItems": 1},
                    },
                    "not": {
                        "properties": {
                            "steering": {"minItems": 1},
                            "follow_up": {"minItems": 1},
                        }
                    },
                },
            },
            {
                "if": {"properties": {"kind": {"const": "steering"}}},
                "then": {
                    "properties": {
                        "follow_up": {"maxItems": 0},
                        "follow_up_images": {"maxItems": 0},
                    }
                },
            },
            {
                "if": {"properties": {"kind": {"const": "follow_up"}}},
                "then": {
                    "properties": {
                        "steering": {"maxItems": 0},
                        "steering_images": {"maxItems": 0},
                    }
                },
            },
        ],
    )

    for name in ("RpcSessionCloned", "RpcSessionForked"):
        derived = _named_definition(definitions, name)
        derived["x-wisp-cross-field-invariants"] = cast(
            JsonValue,
            [
                {
                    "kind": "properties-not-equal",
                    "left_property": "source_session_id",
                    "right_property": "session_id",
                }
            ],
        )
    cloned = _named_definition(definitions, "RpcSessionCloned")
    cloned["allOf"] = cast(
        JsonValue,
        [
            {
                "properties": {
                    "active_leaf_id": {"not": {"type": "null"}},
                    "entry_count": {"minimum": 1},
                }
            }
        ],
    )

    navigated = _named_definition(definitions, "RpcSessionTreeNavigated")
    navigated["x-wisp-cross-field-invariants"] = cast(
        JsonValue,
        [
            {
                "kind": "boolean-reports-property-change",
                "boolean_property": "changed",
                "current_property": "active_leaf_id",
                "previous_property": "previous_active_leaf_id",
            }
        ],
    )
    unreverted = _named_definition(definitions, "RpcSessionTreeUnreverted")
    unreverted["x-wisp-cross-field-invariants"] = cast(
        JsonValue,
        [
            {
                "kind": "properties-not-equal",
                "left_property": "previous_active_leaf_id",
                "right_property": "active_leaf_id",
            }
        ],
    )


def _adapter_models(adapter: TypeAdapter[T]) -> dict[str, type[BaseModel]]:
    models: dict[str, type[BaseModel]] = {}
    visited: set[int] = set()

    def visit(value: object) -> None:
        value_id = id(value)
        if value_id in visited:
            return
        visited.add(value_id)
        if isinstance(value, Mapping):
            model = value.get("cls")
            if isinstance(model, type) and issubclass(model, BaseModel):
                existing = models.get(model.__name__)
                if existing is not None and existing is not model:
                    raise RuntimeError(f"duplicate protocol model name: {model.__name__}")
                models[model.__name__] = model
            for member in value.values():
                visit(member)
        elif isinstance(value, (list, tuple)):
            for member in value:
                visit(member)

    visit(adapter.core_schema)
    return models


def _schema_for_model(adapter: TypeAdapter[T], *, title: str) -> JsonObject:
    schema = cast(JsonObject, deepcopy(adapter.json_schema(mode="validation")))
    schema["$schema"] = JSON_SCHEMA_DIALECT
    schema["title"] = title
    return schema


def _require_root_property(schema: JsonObject, property_name: str) -> None:
    _require_property(schema, property_name)


def _require_discriminator_property(schema: JsonObject, property_name: str) -> None:
    mapping = _discriminator_mapping(schema)
    if not mapping:
        raise RuntimeError("generated protocol union has no discriminator mapping")
    for reference in mapping.values():
        definition = _local_definition(schema, reference)
        _require_property(definition, property_name)


def _discriminator_mapping(schema: JsonObject) -> dict[str, str]:
    discriminator = _object_member(schema, "discriminator")
    raw_mapping = discriminator.get("mapping")
    if not isinstance(raw_mapping, dict) or not all(
        isinstance(key, str) and isinstance(value, str) for key, value in raw_mapping.items()
    ):
        raise RuntimeError("generated protocol discriminator mapping is invalid")
    return cast(dict[str, str], raw_mapping)


def _local_definition(schema: JsonObject, reference: str) -> JsonObject:
    prefix = "#/$defs/"
    if not reference.startswith(prefix):
        raise RuntimeError(f"generated protocol schema contains a non-local reference: {reference}")
    definitions = _object_member(schema, "$defs")
    return _named_definition(definitions, reference.removeprefix(prefix))


def _named_definition(definitions: JsonObject, name: str) -> JsonObject:
    definition = definitions.get(name)
    if not isinstance(definition, dict):
        raise RuntimeError(f"generated protocol schema is missing definition: {name}")
    return definition


def _require_property(schema: JsonObject, property_name: str) -> None:
    properties = _object_member(schema, "properties")
    if property_name not in properties:
        raise RuntimeError(f"generated protocol schema is missing property: {property_name}")
    raw_required = schema.get("required", [])
    if not isinstance(raw_required, list) or not all(
        isinstance(value, str) for value in raw_required
    ):
        raise RuntimeError("generated protocol schema has an invalid required field list")
    required = cast(list[str], raw_required)
    if property_name not in required:
        required.append(property_name)
    schema["required"] = [cast(JsonValue, value) for value in required]


def _object_member(value: Mapping[str, JsonValue], key: str) -> JsonObject:
    member = value.get(key)
    if not isinstance(member, dict):
        raise RuntimeError(f"generated protocol schema is missing object member: {key}")
    return member


def _remove_null(schema: JsonObject) -> None:
    variants = schema.get("anyOf")
    if isinstance(variants, list):
        schema["anyOf"] = [
            variant
            for variant in variants
            if not isinstance(variant, dict) or variant.get("type") != "null"
        ]


def _single_non_null_variant(schema: JsonObject) -> JsonObject:
    variants = schema.get("anyOf")
    if isinstance(variants, list):
        object_variants = [variant for variant in variants if isinstance(variant, dict)]
        if len(object_variants) == 1:
            return object_variants[0]
    return schema


def _remove_number(schema: JsonObject) -> None:
    variants = schema.get("anyOf")
    if isinstance(variants, list):
        string_variants = [
            variant
            for variant in variants
            if not isinstance(variant, dict) or variant.get("type") != "number"
        ]
        for variant in string_variants:
            if isinstance(variant, dict) and variant.get("type") == "string":
                variant["pattern"] = _DECIMAL_STRING_PATTERN
        schema["anyOf"] = string_variants
    elif schema.get("type") == "number":
        schema["type"] = "string"
        schema["pattern"] = _DECIMAL_STRING_PATTERN


def _contains_type(annotation: object, target: type[object]) -> bool:
    if annotation is target:
        return True
    origin = get_origin(annotation)
    if origin in {Annotated, UnionType} or origin is not None:
        return any(_contains_type(argument, target) for argument in get_args(annotation))
    return False


def _sha256(content: str) -> str:
    return hashlib.sha256(content.encode("utf-8")).hexdigest()


def _serialize(value: JsonObject) -> str:
    return f"{json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False)}\n"


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--write", action="store_true", help="write generated schema artifacts")
    action.add_argument("--check", action="store_true", help="fail if schema artifacts are stale")
    action.add_argument("--archive", type=Path, help="write a deterministic release archive")
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=DEFAULT_SCHEMA_DIRECTORY,
        help=f"artifact directory (default: {DEFAULT_SCHEMA_DIRECTORY})",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    output_directory = cast(Path, args.output_dir)
    archive = cast(Path | None, args.archive)
    if args.write:
        write_protocol_artifacts(output_directory)
        return 0
    if archive is not None:
        write_protocol_archive(archive)
        return 0
    stale = stale_protocol_artifacts(output_directory)
    if not stale:
        return 0
    for filename in stale:
        print(f"stale generated protocol artifact: {filename}", file=sys.stderr)
    print(
        "regenerate with: uv run python -m wisp.rpc.protocol_schema --write",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
