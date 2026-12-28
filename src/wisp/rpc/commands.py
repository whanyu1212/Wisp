"""Typed command models for Wisp JSONL RPC clients."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field as dataclass_field
from types import MappingProxyType
from typing import Annotated, Literal, Self

from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    ModelWrapValidatorHandler,
    StringConstraints,
    TypeAdapter,
    ValidationError,
    field_validator,
    model_validator,
)
from typing_extensions import TypeAliasType

from wisp.config.settings import validate_tui_keybindings_map
from wisp.events import (
    MAX_RPC_MODEL_EFFORT_CHARS,
    MAX_RPC_MODEL_ID_CHARS,
    MAX_RPC_PROVIDER_ID_CHARS,
    AgentMode,
    CodemodePresentation,
    CodemodeSetting,
    ImagePart,
    PermissionMode,
    QueueKind,
    QueueMode,
    RpcMcpServerLaunch,
    TuiImageProtocol,
)
from wisp.images import MAX_IMAGE_BYTES
from wisp.mcp.config import MAX_MCP_TOOL_OVERRIDES, McpToolExposure
from wisp.project_files import (
    MAX_PROJECT_PATH_CHARS,
    PROJECT_DIRECTORY_PATTERN,
    is_display_safe_path,
)
from wisp.sessions.jsonl import SAVED_SESSION_ID_PATTERN
from wisp.sessions.pagination import SessionTreeView
from wisp.validation import redact_validation_error_inputs

ApprovalScope = TypeAliasType(
    "ApprovalScope",
    Literal["once", "tool_session", "all_session", "all_project", "command_prefix_project"],
)

MAX_RPC_COMMAND_ID_CHARS = 256
MAX_RPC_MCP_SERVER_NAME_CHARS = 64
MAX_RPC_MCP_SNIPPET_CHARS = 65_536
# Registered MCP tool names are provider-safe, so no longer than this.
MAX_RPC_MCP_TOOL_NAME_CHARS = 64
RpcMcpToolName = TypeAliasType(
    "RpcMcpToolName",
    Annotated[str, StringConstraints(min_length=1, max_length=MAX_RPC_MCP_TOOL_NAME_CHARS)],
)
MAX_RPC_COMMAND_TYPE_CHARS = 64
MAX_RPC_SHELL_COMMAND_CHARS = 32_768
MAX_RPC_API_KEY_CHARS = 8_192
MAX_RPC_UPDATE_VERSION_CHARS = 64
MAX_RPC_PROTECTED_PATHS = 256
MAX_RPC_PROTECTED_PATH_CHARS = 512
# Base64 of the largest image Wisp accepts: 4 characters per 3 bytes, padded.
MAX_RPC_IMAGE_BASE64_CHARS = -(-MAX_IMAGE_BYTES // 3) * 4
# Six full-size images stay under the 64 MiB live frame limit, so an image-heavy
# message is rejected as a command rather than dropping the connection.
MAX_RPC_MESSAGE_IMAGES = 6
# One image file, base64-encoded; its format is identified from the decoded bytes.
RpcImageData = TypeAliasType(
    "RpcImageData",
    Annotated[str, StringConstraints(min_length=1, max_length=MAX_RPC_IMAGE_BASE64_CHARS)],
)
STORE_API_KEY_SECRET_FIELD = "_api_key"
# Secret-bearing fields by command type. Before a command is queued, each one is
# moved under its underscore-prefixed name and wrapped so the retained payload
# never prints it; `provided_fields` reports it under its submitted name.
_SECRET_FIELDS: dict[str, tuple[str, ...]] = {
    "store_api_key": ("api_key",),
    "add_mcp_server": ("env", "headers"),
    "preview_mcp_snippet": ("snippet",),
    "add_plugin_marketplace": ("source",),
}


@dataclass(frozen=True)
class _RpcSecretValue:
    value: object = dataclass_field(repr=False)

    def __repr__(self) -> str:
        return "<redacted>"

    __str__ = __repr__


def detach_secret_fields(command: dict[str, object]) -> dict[str, object]:
    """Move a command's secret fields into redacted values before queueing or logging."""

    fields = [
        field for field in _SECRET_FIELDS.get(rpc_command_type(command), ()) if field in command
    ]
    if not fields:
        return command
    detached = dict(command)
    for field in fields:
        detached[f"_{field}"] = _RpcSecretValue(detached.pop(field))
    return detached


def take_store_api_key(command: dict[str, object]) -> object | None:
    """Remove and reveal a detached API key only at the storage boundary."""

    value = command.pop("api_key", None)
    if value is None:
        value = command.pop(STORE_API_KEY_SECRET_FIELD, None)
    return value.value if isinstance(value, _RpcSecretValue) else value


def rpc_command_payload_size(command: Mapping[str, object]) -> int:
    """Return the wire-size equivalent without making secrets printable."""

    sized = {
        key: value.value if isinstance(value, _RpcSecretValue) else value
        for key, value in command.items()
    }
    return len(
        json.dumps(
            sized,
            ensure_ascii=False,
            allow_nan=False,
            separators=(",", ":"),
        ).encode("utf-8")
    )


QUEUE_RPC_COMMAND_TYPES = frozenset(
    {
        "clear_queue",
        "follow_up",
        "get_queue_state",
        "pop_queue",
        "set_queue_mode",
        "steer",
    }
)


class RpcCommandModel(BaseModel):
    """Base class for RPC commands sent to `wisp --mode rpc`."""

    model_config = ConfigDict(extra="forbid", frozen=True, strict=True)

    id: str | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_COMMAND_ID_CHARS,
    )

    def to_json_line(self) -> str:
        """Serialize this command as one JSONL command line."""

        return f"{self.model_dump_json(exclude_none=True)}\n"


class PromptCommand(RpcCommandModel):
    """Run one agent turn."""

    type: Literal["prompt"] = "prompt"
    prompt: str
    saved_session_id: str | None = Field(
        default=None,
        min_length=32,
        max_length=32,
        pattern=SAVED_SESSION_ID_PATTERN,
        description="Full ID of a saved session explicitly shared for reads during this run.",
    )
    # Omitted rather than empty when nothing is attached, like Message.images.
    images: tuple[RpcImageData | ImagePart, ...] | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_MESSAGE_IMAGES,
        repr=False,
        description=(
            "Images attached to this user message, in order: each a base64-encoded image "
            "file, or a reference to an image already in the session's store."
        ),
    )


class InitCommand(RpcCommandModel):
    """Inspect the active project and create its root AGENTS.md."""

    type: Literal["init"] = "init"


class CompactCommand(RpcCommandModel):
    """Compact the active persisted session context."""

    type: Literal["compact"] = "compact"
    instructions: str | None = None


class GetSessionStatsCommand(RpcCommandModel):
    """Return lifetime usage and current context-budget statistics."""

    type: Literal["get_session_stats"] = "get_session_stats"


class GetStateCommand(RpcCommandModel):
    """Return an immediate in-memory RPC state snapshot."""

    type: Literal["get_state"] = "get_state"


class GetPermissionsCommand(RpcCommandModel):
    """Read the active and saved project permission modes."""

    type: Literal["get_permissions"] = "get_permissions"


class SetPermissionsCommand(RpcCommandModel):
    """Save the project permission mode and reset temporary tool grants."""

    type: Literal["set_permissions"] = "set_permissions"
    mode: PermissionMode


class RevokeCommandRuleCommand(RpcCommandModel):
    """Remove one saved per-project command-prefix allow rule."""

    type: Literal["revoke_command_rule"] = "revoke_command_rule"
    prefix: str = Field(min_length=1, max_length=128)


class GetCodemodeCommand(RpcCommandModel):
    """Read the codemode setting and whether the next run would offer the tool."""

    type: Literal["get_codemode"] = "get_codemode"


class SetCodemodeCommand(RpcCommandModel):
    """Apply a codemode setting from the next run and save it as the user setting."""

    type: Literal["set_codemode"] = "set_codemode"
    setting: CodemodeSetting
    presentation: CodemodePresentation | None = None


class GetSubagentsCommand(RpcCommandModel):
    """Read the subagents setting and what the next run's subagents would use."""

    type: Literal["get_subagents"] = "get_subagents"


class SetSubagentsCommand(RpcCommandModel):
    """Turn subagents on or off from the next run and save it as the user setting."""

    type: Literal["set_subagents"] = "set_subagents"
    enabled: bool


class SetSubagentModelCommand(RpcCommandModel):
    """Choose the model fresh subagents use from the next run and save it.

    ``model`` names a model on the session's provider; None clears the choice, so
    subagents use the session's model. When the model catalog lists the provider
    without that model the command fails and nothing changes. The reply is
    ``rpc.subagents``.
    """

    type: Literal["set_subagent_model"] = "set_subagent_model"
    # Trimmed like the setting it saves; a blank name is rejected, not saved.
    model: (
        Annotated[
            str,
            StringConstraints(
                strip_whitespace=True, min_length=1, max_length=MAX_RPC_MODEL_ID_CHARS
            ),
        ]
        | None
    )


class ChangeDirectoryCommand(RpcCommandModel):
    """Move the session's working directory to another folder in its project.

    It waits for running work and never applies in the middle of a prompt. The
    reply is the saved ``session.directory_changed`` move, when one was saved,
    then ``rpc.workspace`` for the new folder.
    """

    type: Literal["change_directory"] = "change_directory"
    # Absolute, ``~``, or relative to the current working directory.
    path: str = Field(min_length=1, max_length=4096)


class GetCommandsCommand(RpcCommandModel):
    """Return an immediate in-memory command registry snapshot."""

    type: Literal["get_commands"] = "get_commands"


class GetModelCatalogCommand(RpcCommandModel):
    """Return the effective provider/model/effort catalog."""

    type: Literal["get_model_catalog"] = "get_model_catalog"


class GetConnectionCatalogCommand(RpcCommandModel):
    """Return the sanitized provider connection catalog."""

    type: Literal["get_connection_catalog"] = "get_connection_catalog"


class StoreApiKeyCommand(RpcCommandModel):
    """Persist one provider API key through the secret-bearing command path."""

    type: Literal["store_api_key"] = "store_api_key"
    provider: str = Field(min_length=1, max_length=MAX_RPC_PROVIDER_ID_CHARS)
    api_key: str = Field(min_length=1, max_length=MAX_RPC_API_KEY_CHARS, repr=False)

    @model_validator(mode="wrap")
    @classmethod
    def _redact_api_key_validation_errors(
        cls,
        value: object,
        handler: ModelWrapValidatorHandler[Self],
    ) -> Self:
        try:
            return handler(value)
        except ValidationError as exc:
            raise redact_validation_error_inputs(exc, field="api_key") from None

    def __repr__(self) -> str:
        return (
            f"StoreApiKeyCommand(id={self.id!r}, provider={self.provider!r}, api_key='<redacted>')"
        )


class DisconnectProviderCommand(RpcCommandModel):
    """Remove stored credentials for one provider."""

    type: Literal["disconnect_provider"] = "disconnect_provider"
    provider: str = Field(min_length=1, max_length=MAX_RPC_PROVIDER_ID_CHARS)


class BeginDeviceCodeCommand(RpcCommandModel):
    """Start a backend-owned device-code connection flow."""

    type: Literal["begin_device_code"] = "begin_device_code"
    provider: str = Field(min_length=1, max_length=MAX_RPC_PROVIDER_ID_CHARS)


class GetGitDiffCommand(RpcCommandModel):
    """Read a bounded HEAD-to-working-tree snapshot under active file policy."""

    type: Literal["get_git_diff"] = "get_git_diff"


class GetProjectFilesCommand(RpcCommandModel):
    """Discover bounded metadata using only backend-owned root and policy."""

    type: Literal["get_project_files"] = "get_project_files"
    directory: str | None = Field(
        default=None, max_length=MAX_PROJECT_PATH_CHARS, pattern=PROJECT_DIRECTORY_PATTERN
    )
    progressive: bool | None = Field(default=None, strict=True)

    @field_validator("directory")
    @classmethod
    def _require_display_safe_directory(cls, value: str | None) -> str | None:
        if value and not is_display_safe_path(value):
            raise ValueError("Directory scope must be a display-safe relative UTF-8 path")
        return value

    @model_validator(mode="after")
    def _require_full_scan_for_progress(self) -> Self:
        if self.progressive and self.directory is not None:
            raise ValueError("Progressive discovery requires a full project scan")
        return self


class GetSkillsCommand(RpcCommandModel):
    """Return the active immutable skill catalog snapshot."""

    type: Literal["get_skills"] = "get_skills"


class GetPluginsCommand(RpcCommandModel):
    """Return registered plugin marketplaces and installed plugins."""

    type: Literal["get_plugins"] = "get_plugins"


class AddPluginMarketplaceCommand(RpcCommandModel):
    """Fetch and register a plugin marketplace."""

    type: Literal["add_plugin_marketplace"] = "add_plugin_marketplace"
    # Marketplace URLs can carry userinfo credentials, so keep them redacted in logs/errors.
    source: str = Field(min_length=1, max_length=2048, repr=False)
    name: str | None = Field(default=None, min_length=1, max_length=64)
    ref: str | None = Field(default=None, min_length=1, max_length=256)

    @model_validator(mode="wrap")
    @classmethod
    def _redact_validation_errors(
        cls,
        value: object,
        handler: ModelWrapValidatorHandler[Self],
    ) -> Self:
        try:
            return handler(value)
        except ValidationError as exc:
            raise redact_validation_error_inputs(exc) from None

    def __repr__(self) -> str:
        return (
            f"AddPluginMarketplaceCommand(id={self.id!r}, source='<redacted>', "
            f"name={self.name!r}, ref={self.ref!r})"
        )

    __str__ = __repr__


class RemovePluginMarketplaceCommand(RpcCommandModel):
    """Unregister a plugin marketplace and remove its materialized snapshots."""

    type: Literal["remove_plugin_marketplace"] = "remove_plugin_marketplace"
    name: str = Field(min_length=1, max_length=64)
    force: bool = False


class UpdatePluginMarketplaceCommand(RpcCommandModel):
    """Refresh one or all registered plugin marketplaces."""

    type: Literal["update_plugin_marketplace"] = "update_plugin_marketplace"
    name: str | None = Field(default=None, min_length=1, max_length=64)


class InstallPluginCommand(RpcCommandModel):
    """Install a plugin from a registered marketplace and refresh live skills."""

    type: Literal["install_plugin"] = "install_plugin"
    spec: str = Field(min_length=1, max_length=256)


class UninstallPluginCommand(RpcCommandModel):
    """Uninstall a plugin and refresh live skills."""

    type: Literal["uninstall_plugin"] = "uninstall_plugin"
    spec: str = Field(min_length=1, max_length=256)
    purge_data: bool = False


class SetPluginEnabledCommand(RpcCommandModel):
    """Enable or disable an installed plugin and refresh live skills."""

    type: Literal["set_plugin_enabled"] = "set_plugin_enabled"
    spec: str = Field(min_length=1, max_length=256)
    enabled: bool


class UpdatePluginCommand(RpcCommandModel):
    """Update one or all installed plugins and refresh live skills."""

    type: Literal["update_plugin"] = "update_plugin"
    spec: str | None = Field(default=None, min_length=1, max_length=256)


class SetPluginMcpServerApprovedCommand(RpcCommandModel):
    """Approve or revoke launch confirmation for one MCP server bundled by a plugin."""

    type: Literal["set_plugin_mcp_server_approved"] = "set_plugin_mcp_server_approved"
    spec: str = Field(min_length=1, max_length=256)
    server_name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)
    approved: bool
    expected: RpcMcpServerLaunch | None = None

    @model_validator(mode="after")
    def _require_expected_when_approving(self) -> Self:
        if self.approved and self.expected is None:
            raise ValueError("approving a plugin MCP server requires the confirmed launch settings")
        return self


class GetMcpStatusCommand(RpcCommandModel):
    """Return sanitized MCP server and registered-tool status."""

    type: Literal["get_mcp_status"] = "get_mcp_status"


class AddMcpServerCommand(RpcCommandModel):
    """Save an MCP server to the user settings, then restart MCP servers.

    The entry has the shape of one ``mcp_servers`` settings entry. ``env`` and
    ``headers`` hold literal values the user entered; they are written to the
    settings file and never echoed in events, errors, or this model's repr. Adding a
    server is the user's decision: a frontend must show the exact command and
    arguments or URL, the ``env_from`` names, and the variables ``headers_from``
    sends to the URL, and have the user confirm before sending it.
    """

    type: Literal["add_mcp_server"] = "add_mcp_server"
    name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)
    command: str | None = Field(default=None, min_length=1)
    # The wrap validator below sees JSON arrays as lists, which strict tuples reject.
    args: tuple[str, ...] = Field(default=(), strict=False)
    url: str | None = Field(default=None, min_length=1)
    env: dict[str, str] = Field(default_factory=dict, repr=False)
    env_from: tuple[str, ...] = Field(default=(), strict=False)
    headers: dict[str, str] = Field(default_factory=dict, repr=False)
    headers_from: dict[str, str] = Field(default_factory=dict)
    replace: bool = False

    @model_validator(mode="wrap")
    @classmethod
    def _redact_validation_errors(
        cls,
        value: object,
        handler: ModelWrapValidatorHandler[Self],
    ) -> Self:
        # Errors outside `env` can still carry the whole payload as their input.
        try:
            return handler(value)
        except ValidationError as exc:
            raise redact_validation_error_inputs(exc) from None

    def __repr__(self) -> str:
        return (
            f"AddMcpServerCommand(id={self.id!r}, name={self.name!r}, command={self.command!r}, "
            f"args={self.args!r}, url={self.url!r}, env=<{len(self.env)} hidden>, "
            f"env_from={self.env_from!r}, headers=<{len(self.headers)} hidden>, "
            f"headers_from={self.headers_from!r}, replace={self.replace!r})"
        )

    __str__ = __repr__


class RemoveMcpServerCommand(RpcCommandModel):
    """Remove an MCP server from the user settings, then restart MCP servers."""

    type: Literal["remove_mcp_server"] = "remove_mcp_server"
    name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)


class SetMcpServerEnabledCommand(RpcCommandModel):
    """Enable or disable an MCP server in the user settings, then restart MCP servers.

    Enabling a server is the user's decision, as adding one is. ``expected`` is
    required when enabling: it is the ``launch`` from the ``rpc.mcp`` status that the
    user was shown and confirmed, and the server is enabled only if its saved
    settings still match it.
    """

    type: Literal["set_mcp_server_enabled"] = "set_mcp_server_enabled"
    name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)
    enabled: bool
    expected: RpcMcpServerLaunch | None = None

    @model_validator(mode="after")
    def _require_expected_when_enabling(self) -> Self:
        if self.enabled and self.expected is None:
            raise ValueError("enabling an MCP server requires the confirmed launch settings")
        return self


class MarkMcpToolsReadOnlyCommand(RpcCommandModel):
    """Mark tools read-only in an MCP server's user settings, then restart MCP servers.

    Marking a tool read-only lets subagents and plan mode call it,
    and lets it run without approval, so it is the user's decision. ``tool_names``
    are the tools the user was shown and confirmed, from the server's
    ``read_only_hint_tool_names`` in the ``rpc.mcp`` status. Nothing is saved unless
    every one is still hinted by the running server, none already has a
    `tool_safety` entry, and the server's saved settings are still the ones it was
    started with.
    """

    type: Literal["mark_mcp_tools_read_only"] = "mark_mcp_tools_read_only"
    name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)
    # JSON arrays arrive as lists, which strict tuples reject.
    tool_names: tuple[RpcMcpToolName, ...] = Field(
        min_length=1, max_length=MAX_MCP_TOOL_OVERRIDES, strict=False
    )


class PreviewMcpSnippetCommand(RpcCommandModel):
    """Parse a pasted ``{"mcpServers": {...}}`` snippet without saving anything.

    The reply lists each server's launch settings with environment variables named
    only. A snippet can hold real secret values, so it is treated like an API key: it
    is never echoed in events, errors, or this model's repr.
    """

    type: Literal["preview_mcp_snippet"] = "preview_mcp_snippet"
    snippet: str = Field(min_length=1, max_length=MAX_RPC_MCP_SNIPPET_CHARS, repr=False)

    @model_validator(mode="wrap")
    @classmethod
    def _redact_validation_errors(
        cls,
        value: object,
        handler: ModelWrapValidatorHandler[Self],
    ) -> Self:
        try:
            return handler(value)
        except ValidationError as exc:
            raise redact_validation_error_inputs(exc) from None

    def __repr__(self) -> str:
        return f"PreviewMcpSnippetCommand(id={self.id!r}, snippet=<{len(self.snippet)} chars>)"

    __str__ = __repr__


class ReconnectMcpCommand(RpcCommandModel):
    """Reload MCP servers from the user settings and restart them."""

    type: Literal["reconnect_mcp"] = "reconnect_mcp"


class LoginMcpServerCommand(RpcCommandModel):
    """Sign in to an HTTP MCP server with OAuth, then restart MCP servers.

    The host opens the authorization page in the user's browser and reports it
    as ``rpc.mcp.login``; the command finishes when the browser returns, the
    sign-in times out, or the command is cancelled.
    """

    type: Literal["login_mcp_server"] = "login_mcp_server"
    name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)


class LogoutMcpServerCommand(RpcCommandModel):
    """Forget an MCP server's OAuth sign-in, then restart MCP servers."""

    type: Literal["logout_mcp_server"] = "logout_mcp_server"
    name: str = Field(min_length=1, max_length=MAX_RPC_MCP_SERVER_NAME_CHARS)


class GetMessagesCommand(RpcCommandModel):
    """Return one page, or stream bounded older pages for full history hydration."""

    type: Literal["get_messages"] = "get_messages"
    session_id: str | None = Field(default=None, min_length=1)
    limit: int = Field(default=200, ge=1, le=500, strict=True)
    before_entry_id: str | None = Field(default=None, min_length=1)
    after_entry_id: str | None = Field(default=None, min_length=1)
    entry_ids: tuple[str, ...] | None = Field(default=None, min_length=1, max_length=16)
    complete_structure: bool | None = Field(default=None, strict=True)
    stream_older: bool | None = Field(default=None, strict=True)
    full_content: bool | None = Field(default=None, strict=True)
    allow_during_prompt: bool | None = Field(default=None, strict=True)

    @model_validator(mode="after")
    def _validate_cursor_direction(self) -> GetMessagesCommand:
        if self.before_entry_id is not None and self.after_entry_id is not None:
            raise ValueError("message page cursors are mutually exclusive")
        if self.stream_older and (
            self.session_id is None or self.before_entry_id is None or not self.complete_structure
        ):
            raise ValueError(
                "stream_older requires session_id, before_entry_id and complete_structure"
            )
        entry_ids = self.entry_ids or ()
        if self.entry_ids is not None and (
            self.before_entry_id is not None or self.after_entry_id is not None
        ):
            raise ValueError("exact message entry IDs cannot be combined with page cursors")
        if any(not entry_id for entry_id in entry_ids):
            raise ValueError("message entry IDs must be non-empty")
        if len(set(entry_ids)) != len(entry_ids):
            raise ValueError("message entry IDs must be unique")
        if self.full_content and not entry_ids:
            raise ValueError("full message content requires exact entry IDs")
        if self.full_content and len(entry_ids) != 1:
            raise ValueError("full message content requires exactly one entry ID")
        return self


class GetSessionsCommand(RpcCommandModel):
    """Return a bounded catalog of persisted sessions."""

    type: Literal["get_sessions"] = "get_sessions"
    limit: int = Field(default=50, ge=0, le=200, strict=True)
    query: str | None = Field(default=None, max_length=1024)
    cursor: str | None = Field(default=None, min_length=1, max_length=4096)
    read_only: bool | None = Field(
        default=None,
        description="List committed session metadata without repairing files or creating locks.",
    )

    @model_validator(mode="after")
    def _validate_catalog_query(self) -> Self:
        if self.query is not None and len(self.query.encode("utf-8")) > 1024:
            raise ValueError("Session query exceeds 1024 UTF-8 bytes")
        return self


class NewSessionCommand(RpcCommandModel):
    """Deselect the active session so the next prompt starts a fresh one."""

    type: Literal["new_session"] = "new_session"


class SelectSessionCommand(RpcCommandModel):
    """Select a persisted session as the active RPC session."""

    type: Literal["select_session"] = "select_session"
    session_id: str = Field(min_length=1)


class CloneSessionCommand(RpcCommandModel):
    """Clone the selected session's active path and select the clone."""

    type: Literal["clone_session"] = "clone_session"


class ForkSessionCommand(RpcCommandModel):
    """Fork before a persisted user message and select the fork."""

    type: Literal["fork_session"] = "fork_session"
    entry_id: str = Field(min_length=1)
    expected_active_leaf_id: str | None = Field(default=None, min_length=1)


class GetSessionTreeCommand(RpcCommandModel):
    """Return a bounded page of tree nodes or active-path prompts."""

    type: Literal["get_session_tree"] = "get_session_tree"
    limit: int = Field(default=200, ge=1, le=500, strict=True)
    after_entry_id: str | None = Field(default=None, min_length=1)
    view: SessionTreeView = "tree"


class NavigateSessionTreeCommand(RpcCommandModel):
    """Navigate the selected session to one persisted tree entry."""

    type: Literal["navigate_session_tree"] = "navigate_session_tree"
    entry_id: str = Field(min_length=1)


class UnrevertSessionTreeCommand(RpcCommandModel):
    """Reverse the selected session's latest explicit tree navigation."""

    type: Literal["unrevert_session_tree"] = "unrevert_session_tree"


class SetSessionNameCommand(RpcCommandModel):
    """Set or clear one session's display name."""

    type: Literal["set_session_name"] = "set_session_name"
    name: str
    session_id: str | None = Field(default=None, min_length=1)


class DeleteSessionCommand(RpcCommandModel):
    """Delete one inactive saved session and its private scratch folder."""

    type: Literal["delete_session"] = "delete_session"
    session_id: str = Field(min_length=1, max_length=128)


class SteerCommand(RpcCommandModel):
    """Queue text after the active run's current assistant/tool batch."""

    type: Literal["steer"] = "steer"
    content: str
    # Omitted rather than empty when nothing is attached, like Message.images.
    images: tuple[RpcImageData | ImagePart, ...] | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_MESSAGE_IMAGES,
        repr=False,
        description=(
            "Images attached to this user message, in order: each a base64-encoded image "
            "file, or a reference to an image already in the session's store."
        ),
    )


class FollowUpCommand(RpcCommandModel):
    """Queue text for when the active run would otherwise stop."""

    type: Literal["follow_up"] = "follow_up"
    content: str
    # Omitted rather than empty when nothing is attached, like Message.images.
    images: tuple[RpcImageData | ImagePart, ...] | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_MESSAGE_IMAGES,
        repr=False,
        description=(
            "Images attached to this user message, in order: each a base64-encoded image "
            "file, or a reference to an image already in the session's store."
        ),
    )


class GetQueueStateCommand(RpcCommandModel):
    """Return the active or retained queue state."""

    type: Literal["get_queue_state"] = "get_queue_state"


class SetQueueModeCommand(RpcCommandModel):
    """Set one active queue's drain mode."""

    type: Literal["set_queue_mode"] = "set_queue_mode"
    kind: QueueKind
    mode: QueueMode
    expected_token: str | None = Field(default=None, min_length=1, max_length=128)


class PopQueueCommand(RpcCommandModel):
    """Remove the latest item from one active queue."""

    type: Literal["pop_queue"] = "pop_queue"
    kind: QueueKind
    expected_token: str | None = Field(default=None, min_length=1, max_length=128)


class ClearQueueCommand(RpcCommandModel):
    """Clear one or both active queues."""

    type: Literal["clear_queue"] = "clear_queue"
    kind: QueueKind | None = None
    expected_token: str | None = Field(default=None, min_length=1, max_length=128)


class CancelCommand(RpcCommandModel):
    """Cancel a running prompt or compact command."""

    type: Literal["cancel"] = "cancel"
    target_id: str = Field(min_length=1)


class BackgroundToolCallCommand(RpcCommandModel):
    """Move a running foreground ``bash`` call to the background, for the user.

    It runs beside the active run. The call ends with the id of the background
    process it became, which tells the agent when it stops; the command fails when
    no foreground ``bash`` call with this id is running.
    """

    type: Literal["background_tool_call"] = "background_tool_call"
    call_id: str = Field(min_length=1, max_length=256)


class CancelProcessCommand(RpcCommandModel):
    """Stop a background process the agent started, on the user's behalf.

    It runs beside any active command. The process's exit is published as
    ``process.ended`` with state ``cancelled``; the command fails when no running
    background process has this id.
    """

    type: Literal["cancel_process"] = "cancel_process"
    process_id: str = Field(min_length=1, max_length=128)


class GetProcessesCommand(RpcCommandModel):
    """List the session's background processes, running or ended.

    It runs beside any active command and replies with ``rpc.processes``.
    """

    type: Literal["get_processes"] = "get_processes"


class GetProcessOutputCommand(RpcCommandModel):
    """Read the latest output of one of the session's background processes.

    It runs beside any active command and replies with ``rpc.process_output``.
    Reading drains nothing: the agent's next poll returns what it would have. The
    command fails when the session has no background process with this id.
    """

    type: Literal["get_process_output"] = "get_process_output"
    process_id: str = Field(min_length=1, max_length=128)


class ApprovalCommand(RpcCommandModel):
    """Resolve a pending tool approval request."""

    type: Literal["approval"] = "approval"
    call_id: str = Field(min_length=1)
    approved: bool
    reason: str | None = None
    scope: ApprovalScope | None = None

    @model_validator(mode="after")
    def _validate_scope(self) -> ApprovalCommand:
        if not self.approved and self.scope is not None:
            raise ValueError("denied approvals must not include an approval scope")
        return self


class TrustCommand(RpcCommandModel):
    """Resolve a pending project-trust request."""

    type: Literal["trust"] = "trust"
    request_id: str = Field(min_length=1)
    trusted: bool
    reason: str | None = None
    transient: bool | None = None


class GetTrustCommand(RpcCommandModel):
    """Read the active project's effective and saved trust state upfront."""

    type: Literal["get_trust"] = "get_trust"


class SetTrustCommand(RpcCommandModel):
    """Set the active project's trust state upfront between active runs."""

    type: Literal["set_trust"] = "set_trust"
    trusted: bool
    transient: bool | None = None


class ForgetTrustCommand(RpcCommandModel):
    """Forget any persisted trust decision for the active project."""

    type: Literal["forget_trust"] = "forget_trust"


class ShutdownCommand(RpcCommandModel):
    """Ask the RPC process to exit cleanly."""

    type: Literal["shutdown"] = "shutdown"


class ReloadCommand(RpcCommandModel):
    """Reload supported file-based settings only when the host is idle."""

    type: Literal["reload"] = "reload"


class ConfigureCommand(RpcCommandModel):
    """Update configuration in sequence, rejecting unresolved model-provider ambiguity."""

    type: Literal["configure"] = "configure"
    provider: str | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_PROVIDER_ID_CHARS,
    )
    model: str | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_MODEL_ID_CHARS,
    )
    effort: str | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_MODEL_EFFORT_CHARS,
    )
    auto_compaction_enabled: bool | None = None
    web_search: bool | None = None
    mode: AgentMode | None = None
    # `to_json_line()` uses `exclude_none=True`, so a bare `effort=None` is
    # indistinguishable on the wire from never having set `effort` at all --
    # the RPC server keys off "effort" in command (dict key presence), not
    # the value, to decide whether to touch agent.effort. This field is the
    # only way a client can explicitly request clearing effort back to the
    # provider's own default: it has no default value that `exclude_none`
    # would ever drop, since `False` is not `None`.
    clear_effort: bool = False
    persist_model_selection: bool = False

    @model_validator(mode="after")
    def _validate_mutation(self) -> ConfigureCommand:
        if not self.clear_effort and all(
            value is None
            for value in (
                self.provider,
                self.model,
                self.effort,
                self.auto_compaction_enabled,
                self.web_search,
                self.mode,
            )
        ):
            raise ValueError("configure commands require an effective mutation")
        if self.clear_effort and self.effort is not None:
            raise ValueError("configure commands cannot set and clear effort together")
        if self.persist_model_selection and not (
            self.provider is not None
            or self.model is not None
            or self.effort is not None
            or self.clear_effort
        ):
            raise ValueError("persist_model_selection requires a model selection mutation")
        return self


class RunShellCommand(RpcCommandModel):
    """Run one user-initiated shell command without adding it to model history."""

    type: Literal["run_shell"] = "run_shell"
    command: str = Field(min_length=1, max_length=MAX_RPC_SHELL_COMMAND_CHARS)
    timeout: int | None = Field(default=None, ge=1, le=3_600, strict=True)

    @model_validator(mode="after")
    def _validate_non_blank_command(self) -> Self:
        if not self.command.strip():
            raise ValueError("Shell command must not be blank")
        return self


UserSettingKey = TypeAliasType(
    "UserSettingKey",
    Literal[
        "provider",
        "model",
        "effort",
        "protected_paths",
        "retry",
        "codex_read_timeout_seconds",
        "context_reserve_tokens",
        "auto_compaction_enabled",
        "auto_session_title",
        "web_search",
        "wake_on_process_exit",
        "codemode",
        "codemode_presentation",
        "subagents",
        "subagent_model",
        "mcp_tool_exposure",
        "openai_compatible",
        "tui_images",
        "tui_keybindings",
    ],
)

_UPDATE_SETTINGS_FIELDS: tuple[str, ...] = (
    "provider",
    "model",
    "effort",
    "protected_paths",
    "retry",
    "codex_read_timeout_seconds",
    "context_reserve_tokens",
    "auto_compaction_enabled",
    "auto_session_title",
    "web_search",
    "wake_on_process_exit",
    "codemode",
    "codemode_presentation",
    "subagents",
    "subagent_model",
    "mcp_tool_exposure",
    "openai_compatible",
    "tui_images",
    "tui_keybindings",
)


MAX_RPC_SETTINGS_CLEAR_FIELDS = len(_UPDATE_SETTINGS_FIELDS)


class RpcRetrySettingsInput(BaseModel):
    """Partial retry settings submitted through ``update_settings``."""

    model_config = ConfigDict(extra="forbid", frozen=True, strict=True)

    max_retries: int | None = Field(default=None, ge=0, le=10)
    base_delay_seconds: float | None = Field(default=None, gt=0, le=300, allow_inf_nan=False)
    max_delay_seconds: float | None = Field(default=None, gt=0, le=300, allow_inf_nan=False)

    @model_validator(mode="after")
    def _validate_retry_bounds(self) -> Self:
        if (
            self.max_retries is None
            and self.base_delay_seconds is None
            and self.max_delay_seconds is None
        ):
            raise ValueError("retry settings update requires at least one field")
        if (
            self.base_delay_seconds is not None
            and self.max_delay_seconds is not None
            and self.max_delay_seconds < self.base_delay_seconds
        ):
            raise ValueError("max_delay_seconds must be at least base_delay_seconds")
        return self


class RpcOpenAICompatibleSettingsInput(BaseModel):
    """OpenAI-compatible endpoint settings submitted through ``update_settings``."""

    model_config = ConfigDict(extra="forbid", frozen=True, strict=True, hide_input_in_errors=True)

    provider_name: str = Field(default="openai-compatible", min_length=1, max_length=64)
    base_url: str = Field(min_length=1, max_length=2048)
    default_model: str = Field(min_length=1, max_length=256)
    requires_api_key: bool = True
    ca_bundle: str | None = Field(default=None, min_length=1, max_length=4096)


class CheckUpdateCommand(RpcCommandModel):
    """Check PyPI for a newer compatible Wisp release."""

    type: Literal["check_update"] = "check_update"


class InstallUpdateCommand(RpcCommandModel):
    """Install the latest compatible Wisp release via ``uv tool``."""

    type: Literal["install_update"] = "install_update"
    target_version: str | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_UPDATE_VERSION_CHARS,
    )


class GetSettingsCommand(RpcCommandModel):
    """Inspect sanitized user settings, effective settings, and active overrides."""

    type: Literal["get_settings"] = "get_settings"


class UpdateSettingsCommand(RpcCommandModel):
    """Atomically update or clear safe user-level settings in ``~/.wisp/settings.json``."""

    type: Literal["update_settings"] = "update_settings"
    provider: str | None = Field(default=None, min_length=1, max_length=MAX_RPC_PROVIDER_ID_CHARS)
    model: str | None = Field(default=None, min_length=1, max_length=MAX_RPC_MODEL_ID_CHARS)
    effort: str | None = Field(default=None, min_length=1, max_length=MAX_RPC_MODEL_EFFORT_CHARS)
    protected_paths: (
        tuple[Annotated[str, Field(max_length=MAX_RPC_PROTECTED_PATH_CHARS)], ...] | None
    ) = Field(
        default=None,
        max_length=MAX_RPC_PROTECTED_PATHS,
        strict=False,
    )
    retry: RpcRetrySettingsInput | None = None
    codex_read_timeout_seconds: float | None = Field(default=None, gt=0, allow_inf_nan=False)
    context_reserve_tokens: int | None = Field(default=None, ge=0)
    auto_compaction_enabled: bool | None = None
    auto_session_title: bool | None = None
    web_search: bool | None = None
    wake_on_process_exit: bool | None = None
    codemode: bool | None = None
    codemode_presentation: CodemodePresentation | None = None
    subagents: bool | None = None
    subagent_model: str | None = Field(
        default=None, min_length=1, max_length=MAX_RPC_MODEL_ID_CHARS
    )
    mcp_tool_exposure: McpToolExposure | None = None
    openai_compatible: RpcOpenAICompatibleSettingsInput | None = None
    tui_images: TuiImageProtocol | None = None
    tui_keybindings: (
        dict[
            Annotated[str, Field(min_length=1, max_length=64)],
            tuple[Annotated[str, Field(min_length=1, max_length=64)], ...],
        ]
        | None
    ) = Field(default=None, strict=False)
    clear: tuple[UserSettingKey, ...] | None = Field(
        default=None,
        min_length=1,
        max_length=MAX_RPC_SETTINGS_CLEAR_FIELDS,
        strict=False,
    )

    @model_validator(mode="after")
    def _validate_settings_mutation(self) -> Self:
        has_updates = any(getattr(self, field) is not None for field in _UPDATE_SETTINGS_FIELDS)
        if not has_updates and self.clear is None:
            raise ValueError("update_settings commands require at least one field or clear key")
        if self.clear is not None:
            if len(set(self.clear)) != len(self.clear):
                raise ValueError("update_settings clear keys must be unique")
            overlap = [key for key in self.clear if getattr(self, key) is not None]
            if overlap:
                joined = ", ".join(sorted(overlap))
                raise ValueError(
                    f"update_settings cannot both set and clear the same fields: {joined}"
                )
        if self.tui_keybindings is not None:
            validate_tui_keybindings_map(
                {action: list(chords) for action, chords in self.tui_keybindings.items()}
            )
        return self


RpcCommand = TypeAliasType(
    "RpcCommand",
    Annotated[
        PromptCommand
        | InitCommand
        | CompactCommand
        | GetSessionStatsCommand
        | GetStateCommand
        | GetPermissionsCommand
        | SetPermissionsCommand
        | RevokeCommandRuleCommand
        | GetCodemodeCommand
        | SetCodemodeCommand
        | GetSubagentsCommand
        | SetSubagentsCommand
        | SetSubagentModelCommand
        | GetCommandsCommand
        | GetModelCatalogCommand
        | GetConnectionCatalogCommand
        | StoreApiKeyCommand
        | DisconnectProviderCommand
        | BeginDeviceCodeCommand
        | GetSkillsCommand
        | GetPluginsCommand
        | AddPluginMarketplaceCommand
        | RemovePluginMarketplaceCommand
        | UpdatePluginMarketplaceCommand
        | InstallPluginCommand
        | UninstallPluginCommand
        | SetPluginEnabledCommand
        | UpdatePluginCommand
        | SetPluginMcpServerApprovedCommand
        | GetGitDiffCommand
        | GetProjectFilesCommand
        | GetMcpStatusCommand
        | AddMcpServerCommand
        | RemoveMcpServerCommand
        | SetMcpServerEnabledCommand
        | MarkMcpToolsReadOnlyCommand
        | ReconnectMcpCommand
        | LoginMcpServerCommand
        | LogoutMcpServerCommand
        | PreviewMcpSnippetCommand
        | GetMessagesCommand
        | GetSessionsCommand
        | NewSessionCommand
        | SelectSessionCommand
        | CloneSessionCommand
        | ForkSessionCommand
        | GetSessionTreeCommand
        | NavigateSessionTreeCommand
        | UnrevertSessionTreeCommand
        | SetSessionNameCommand
        | SteerCommand
        | FollowUpCommand
        | GetQueueStateCommand
        | SetQueueModeCommand
        | PopQueueCommand
        | ClearQueueCommand
        | CancelCommand
        | CancelProcessCommand
        | GetProcessesCommand
        | GetProcessOutputCommand
        | BackgroundToolCallCommand
        | ApprovalCommand
        | TrustCommand
        | ShutdownCommand
        | ConfigureCommand
        | ReloadCommand
        | ChangeDirectoryCommand
        | RunShellCommand
        | GetTrustCommand
        | SetTrustCommand
        | ForgetTrustCommand
        | DeleteSessionCommand
        | CheckUpdateCommand
        | InstallUpdateCommand
        | GetSettingsCommand
        | UpdateSettingsCommand,
        Field(discriminator="type"),
    ],
)
RpcCommandAdapter: TypeAdapter[RpcCommand] = TypeAdapter(RpcCommand)


class ProcessWakeCommand(RpcCommandModel):
    """Run the agent on the background-process exits it asked to hear about.

    The host creates it when such a process stops while the session is idle. It is
    not part of ``RpcCommand``, so a client cannot send it.
    """

    type: Literal["process_wake"] = "process_wake"


HostRpcCommand = TypeAliasType("HostRpcCommand", RpcCommand | ProcessWakeCommand)


def rpc_command_type(command: Mapping[str, object]) -> str:
    """Return a bounded command discriminator for lifecycle reporting."""

    command_type = command.get("type")
    return (
        command_type
        if isinstance(command_type, str) and 0 < len(command_type) <= MAX_RPC_COMMAND_TYPE_CHARS
        else "unknown"
    )


@dataclass(frozen=True)
class UnknownCommandEnvelope:
    """Metadata for a forward-compatible command unknown to this Wisp version."""

    command_type: str


@dataclass(frozen=True)
class ParsedRpcCommand:
    """Validated command and retained ingress metadata for scheduling and rejection."""

    value: HostRpcCommand | UnknownCommandEnvelope = dataclass_field(repr=False)
    _payload: Mapping[str, object] = dataclass_field(repr=False)
    payload_size: int

    @classmethod
    def from_known(
        cls,
        command: HostRpcCommand,
        *,
        payload: Mapping[str, object] | None = None,
    ) -> ParsedRpcCommand:
        retained = dict(command.model_dump(exclude_none=True) if payload is None else payload)
        return cls._from_parts(command, retained)

    @classmethod
    def from_unknown(cls, payload: Mapping[str, object]) -> ParsedRpcCommand:
        retained = dict(payload)
        return cls._from_parts(
            UnknownCommandEnvelope(command_type=rpc_command_type(retained)),
            retained,
        )

    @classmethod
    def _from_parts(
        cls,
        value: HostRpcCommand | UnknownCommandEnvelope,
        payload: dict[str, object],
    ) -> ParsedRpcCommand:
        detached = detach_secret_fields(payload)
        return cls(
            value=value,
            _payload=MappingProxyType(detached),
            payload_size=rpc_command_payload_size(detached),
        )

    @property
    def command_type(self) -> str:
        if isinstance(self.value, UnknownCommandEnvelope):
            return self.value.command_type
        return self.value.type

    @property
    def command_id(self) -> str | None:
        command_id = self._payload.get("id")
        return command_id if isinstance(command_id, str) and command_id else None

    @property
    def command_id_error(self) -> str | None:
        """Validate the submitted ID without changing coordinator identity semantics."""
        command_id = self._payload.get("id")
        if command_id is None:
            return None
        if isinstance(command_id, str) and command_id:
            if len(command_id) <= MAX_RPC_COMMAND_ID_CHARS:
                return None
            return f"RPC command id must contain at most {MAX_RPC_COMMAND_ID_CHARS} characters"
        return "RPC command id must be a non-empty string"

    @property
    def known(self) -> HostRpcCommand | None:
        return None if isinstance(self.value, UnknownCommandEnvelope) else self.value

    @property
    def streams_history(self) -> bool:
        return isinstance(self.value, GetMessagesCommand) and self.value.stream_older is True

    @property
    def allows_prompt_read(self) -> bool:
        return isinstance(self.value, GetMessagesCommand) and self.value.allow_during_prompt is True

    @property
    def provided_fields(self) -> frozenset[str]:
        """Return submitted payload field names without exposing their values."""

        secret_fields = {
            f"_{field}": field for fields in _SECRET_FIELDS.values() for field in fields
        }
        return frozenset(secret_fields.get(field, field) for field in self._payload)

    def without_id(self) -> ParsedRpcCommand:
        payload = dict(self._payload)
        payload.pop("id", None)
        value = self.value
        if not isinstance(value, UnknownCommandEnvelope):
            value = value.model_copy(update={"id": None})
        return self._from_parts(value, payload)


def rpc_command_from_json(line: str) -> RpcCommand:
    """Parse one JSONL command line into a typed command model."""

    return RpcCommandAdapter.validate_json(line)
