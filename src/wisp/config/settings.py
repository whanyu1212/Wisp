"""Layered settings resolution for Wisp.

Wisp historically read configuration from environment variables / ``.env`` only.
This module adds a persistent settings layer on top of that: a JSON settings file
in the user's home directory (global) and one in the project directory (project),
resolved with a clear precedence chain.

Precedence, highest to lowest::

    explicit CLI argument
      > environment variable
      > project ./.wisp/settings.json
      > user ~/.wisp/settings.json
      > built-in default

The resolver only fills in the *file* layers. Explicit arguments and environment
variables are applied by :meth:`wisp.config.WispConfig.from_env`, which calls this
module. A settings file is always optional: a missing file contributes nothing, and
a malformed file is skipped with a warning rather than crashing startup — a broken
project config should never make Wisp unusable.
"""

from __future__ import annotations

import json
import os
import stat
import sys
from collections.abc import Collection, Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, Self
from uuid import uuid4

from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    ModelWrapValidatorHandler,
    ValidationError,
    field_serializer,
    field_validator,
    model_validator,
)
from typing_extensions import TypeAliasType

from wisp.mcp.config import MAX_MCP_SERVERS, McpServerConfig, McpToolExposure
from wisp.openai_compatible import OpenAICompatibleSettings
from wisp.retry import RetryPolicy, RetrySettings
from wisp.validation import redact_validation_error_inputs

if TYPE_CHECKING:
    from wisp.events import CodemodePresentation


TuiImageProtocol = TypeAliasType(
    "TuiImageProtocol", Literal["auto", "kitty-unicode", "kitty", "iterm2", "sixel", "halfblock"]
)

GLOBAL_SETTINGS_PATH = Path("~/.wisp/settings.json")
BROWSER_PROFILE_SUBPATH = GLOBAL_SETTINGS_PATH.relative_to("~").with_name("browser-profile")
PROJECT_SETTINGS_DIRNAME = ".wisp"
PROJECT_SETTINGS_FILENAME = "settings.json"
_USER_ONLY_SETTINGS_FIELDS = frozenset(
    {
        "protected_paths",
        "retry",
        "codex_read_timeout_seconds",
        "effort",
        "context_reserve_tokens",
        "auto_compaction_enabled",
        "auto_session_title",
        "web_search",
        "wake_on_process_exit",
        "trusted_permission_mode",
        "codemode",
        "codemode_presentation",
        "subagents",
        "subagent_model",
        "mcp_servers",
        "mcp_tool_exposure",
        "openai_compatible",
        "tui_keybindings",
        "tui_images",
    }
)
USER_ONLY_SETTINGS_FIELDS = _USER_ONLY_SETTINGS_FIELDS
SAFE_EDITABLE_USER_SETTINGS_FIELDS = frozenset(
    {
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
    }
)

_MAX_TUI_KEYBINDINGS_BYTES = 64 * 1024
_MAX_TUI_KEYBINDING_ACTIONS = 64
_MAX_TUI_KEYBINDINGS_PER_ACTION = 8
_MAX_TUI_KEYBINDING_CHARS = 64

# Default glob patterns whose contents tools refuse to read. These guard secrets
# from being pulled into model context by an over-eager read/grep. Bare patterns
# match on basename at any depth; slash-bearing patterns match as a path suffix.
# Tune via the ``protected_paths`` setting (an empty list disables the guard).
#
# TODO(tuning): This default list is a security-vs-friction judgment call worth a
# maintainer's eye. It deliberately does NOT use a broad ``.env.*`` glob, because
# that would also block committed placeholder files (``.env.example``,
# ``.env.sample``, ``.env.template``) that legitimately belong in model context.
# Instead it enumerates the ``.env`` variants that typically hold real secrets.
# Add/remove entries as real-world usage warrants.
DEFAULT_PROTECTED_PATHS: tuple[str, ...] = (
    ".env",
    ".env.local",
    ".env.*.local",
    ".env.dev",
    ".env.development",
    ".env.prod",
    ".env.production",
    ".env.staging",
    ".env.qa",
    ".env.test",
    ".env.secret",
    ".env.secrets",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "id_rsa",
    "id_ed25519",
    "id_dsa",
    "id_ecdsa",
    "credentials.json",
    ".netrc",
    ".pgpass",
    ".wisp/auth.json",
    ".wisp/mcp-auth.json",
    ".wisp/settings.json",
)


class WispSettings(BaseModel):
    """Schema for a Wisp ``settings.json`` file.

    Every field is optional: a settings file only overrides the keys it names.
    Unknown keys are ignored so newer settings files stay loadable by older Wisp
    builds (``extra="ignore"``).
    """

    model_config = ConfigDict(extra="ignore", hide_input_in_errors=True)

    provider: str | None = None
    model: str | None = None
    session_dir: str | None = None
    auth_path: str | None = None
    protected_paths: list[str] | None = None
    retry: RetrySettings | None = None
    codex_read_timeout_seconds: float | None = Field(default=None, gt=0, allow_inf_nan=False)
    effort: str | None = None
    context_reserve_tokens: int | None = Field(default=None, ge=0)
    auto_compaction_enabled: bool | None = None
    auto_session_title: bool | None = None
    web_search: bool | None = None
    wake_on_process_exit: bool | None = None
    trusted_permission_mode: Literal["ask", "auto_commands"] | None = None
    codemode: bool | None = None
    codemode_presentation: Literal["direct_and_codemode", "codemode_only"] | None = None
    subagents: bool | None = None
    subagent_model: str | None = None
    mcp_servers: tuple[McpServerConfig, ...] | None = Field(
        default=None, max_length=MAX_MCP_SERVERS, repr=False
    )
    mcp_tool_exposure: McpToolExposure | None = None
    openai_compatible: OpenAICompatibleSettings | None = None
    tui_images: TuiImageProtocol | None = None
    tui_keybindings: dict[str, list[str]] | None = None

    @field_validator("tui_keybindings", mode="before")
    @classmethod
    def _validate_tui_keybindings(cls, value: Any) -> dict[str, list[str]] | None:
        if value is None:
            return None
        return _validate_tui_keybindings_map(value)

    @model_validator(mode="wrap")
    @classmethod
    def _redact_mcp_validation_inputs(
        cls,
        value: Any,
        handler: ModelWrapValidatorHandler[Self],
    ) -> Self:
        try:
            return handler(value)
        except ValidationError as exc:
            redacted = redact_validation_error_inputs(exc, field="mcp_servers")
            if redacted is exc:
                raise
            raise redacted from None

    @field_validator(
        "mcp_servers",
        mode="before",
        json_schema_input_type=dict[str, dict[str, Any]] | None,
    )
    @classmethod
    def _parse_mcp_servers(cls, value: Any) -> Any:
        if value is None:
            return None
        if not isinstance(value, Mapping):
            raise ValueError("mcp_servers must be a JSON object")
        servers: list[dict[str, object]] = []
        for name, raw_server in value.items():
            if not isinstance(raw_server, Mapping):
                raise ValueError("each MCP server must be a JSON object")
            server = dict(raw_server)
            server["name"] = name
            servers.append(server)
        return servers

    @field_serializer("mcp_servers", when_used="json")
    def _serialize_mcp_servers(
        self,
        value: tuple[McpServerConfig, ...] | None,
    ) -> dict[str, dict[str, Any]] | None:
        if value is None:
            return None
        # `enabled` is written only when false, so enabled entries keep their shape.
        return {
            server.name: server.model_dump(
                mode="json",
                exclude={"name", "enabled"} if server.enabled else {"name"},
                exclude_none=True,
            )
            for server in value
        }

    @field_validator("mcp_servers")
    @classmethod
    def _sort_mcp_servers(
        cls, value: tuple[McpServerConfig, ...] | None
    ) -> tuple[McpServerConfig, ...] | None:
        if value is None:
            return None
        return tuple(sorted(value, key=lambda server: server.name))


class ResolvedSettings(BaseModel):
    """Merged result of the file layers, before env/CLI overrides are applied.

    Values here come purely from settings files (project layered over user). They
    are the second-lowest precedence tier; :class:`WispSettings` fields left unset
    across every file stay ``None`` so higher tiers (env, CLI) or built-in defaults
    win.
    """

    model_config = ConfigDict(frozen=True, hide_input_in_errors=True)

    provider: str | None = None
    model: str | None = None
    session_dir: str | None = None
    auth_path: str | None = None
    protected_paths: tuple[str, ...] | None = None
    retry: RetrySettings | None = None
    codex_read_timeout_seconds: float | None = Field(default=None, gt=0, allow_inf_nan=False)
    effort: str | None = None
    context_reserve_tokens: int | None = Field(default=None, ge=0)
    auto_compaction_enabled: bool | None = None
    auto_session_title: bool | None = None
    web_search: bool | None = None
    wake_on_process_exit: bool | None = None
    trusted_permission_mode: Literal["ask", "auto_commands"] | None = None
    codemode: bool | None = None
    codemode_presentation: Literal["direct_and_codemode", "codemode_only"] | None = None
    subagents: bool | None = None
    subagent_model: str | None = None
    mcp_servers: tuple[McpServerConfig, ...] | None = Field(default=None, repr=False)
    mcp_tool_exposure: McpToolExposure | None = None
    openai_compatible: OpenAICompatibleSettings | None = None
    tui_images: TuiImageProtocol | None = None
    tui_keybindings: dict[str, list[str]] = Field(default_factory=dict)
    # Provenance used only while applying higher-precedence provider overrides.
    # Excluded from serialization because these are resolver details, not settings.
    user_provider: str | None = Field(default=None, exclude=True)
    model_from_user: bool = Field(default=False, exclude=True)


def resolve_settings(
    *,
    project_dir: Path | None = None,
    home_dir: Path | None = None,
    trust_project: bool = False,
    strict: bool = False,
) -> ResolvedSettings:
    """Resolve the file-based settings layers into a single merged view.

    Reads the user (global) settings file first, then overlays the project
    settings file so project keys win. ``project_dir`` defaults to the current
    working directory and ``home_dir`` to the user's home — both are parameters so
    tests can point them at a ``tmp_path``.

    ``trust_project`` gates the project layer on the project-trust decision. A
    project ``.wisp/settings.json`` is project-controlled configuration: it can set
    ``provider``, ``model``, ``session_dir``, and ``auth_path``, redirecting Wisp's
    credential file or overriding user defaults. Applying it from an untrusted repo
    is the same class of bypass as loading an untrusted ``.env``, so when
    ``trust_project`` is ``False`` the project file is ignored entirely and only the
    user layer contributes. Trust is decided *before* this is called (from the
    global store / real-env ``WISP_TRUST``), never from a project-controlled source.

    ``strict=True`` rejects invalid or unreadable files rather than warning and
    dropping their layer; use it when preparing a reload that must keep the current
    configuration on error. Missing files still contribute defaults.

    It defaults to ``False`` (fail-closed): a caller that has not resolved trust must
    not accidentally ingest project settings. Production config construction passes an
    explicit decision via :meth:`wisp.config.WispConfig.from_env`.
    """

    home = home_dir if home_dir is not None else Path.home()
    project = project_dir if project_dir is not None else Path.cwd()

    user_file = user_settings_path(home_dir=home)
    loader = _load_settings_file_strict if strict else _load_settings_file
    user_settings = loader(user_file, secure_permissions=True)

    # An untrusted project contributes nothing: skip its settings file entirely so a
    # cloned repo cannot inject provider/model/session_dir/auth_path. This is
    # fail-closed — an undecided project is treated as untrusted here.
    project_settings = (
        loader(
            project / PROJECT_SETTINGS_DIRNAME / PROJECT_SETTINGS_FILENAME,
            ignored_fields=_USER_ONLY_SETTINGS_FIELDS,
        )
        if trust_project
        else WispSettings()
    )

    return resolve_settings_from_layers(
        user_settings=user_settings,
        project_settings=project_settings,
    )


def resolve_settings_from_layers(
    *,
    user_settings: WispSettings,
    project_settings: WispSettings,
) -> ResolvedSettings:
    """Combine pre-loaded user and project settings using standard precedence."""

    # Project layer wins over user layer key by key. Keep provenance for a model
    # inherited from the user layer so WispConfig can couple it to the user provider
    # only after explicit/environment provider overrides have also been applied.
    # Discarding it here would prevent a later WISP_PROVIDER override from restoring
    # the saved provider and its model.
    project_provider = _coalesce(project_settings.provider)
    user_provider = _coalesce(user_settings.provider)
    project_model = _coalesce(project_settings.model)
    user_model = _coalesce(user_settings.model)
    #
    # ``protected_paths`` is a SECURITY policy and is deliberately taken from the
    # USER layer only — even for a trusted project. A project ``.wisp/settings.json``
    # is project-controlled, so honoring its ``protected_paths`` would let a repo ship
    # ``{"protected_paths": []}`` to disable the secret-file guard and expose its own
    # ``.env`` to the model. The project may not weaken (or set) this policy.
    # Retry policy is also user-only: a project must not be able to increase API
    # spending or force a user to wait longer by changing its local settings.
    # Effort is user-only for the same reason as retry: it directly controls
    # per-request cost/latency (a higher reasoning tier means more tokens), so a
    # project must not be able to force an expensive tier on every prompt just by
    # being trusted for read/write access.
    # Web search is user-only for the same reason: each search is billed to the
    # user's provider account, so a project must not be able to switch it on.
    # MCP server definitions are user-only because they name commands that Wisp may
    # later execute; project trust never grants authority to configure executables.
    # MCP tool exposure is user-only too: it decides what the model sees and costs.
    return ResolvedSettings(
        provider=project_provider or user_provider,
        model=project_model or user_model,
        session_dir=_coalesce(project_settings.session_dir, user_settings.session_dir),
        auth_path=_coalesce(project_settings.auth_path, user_settings.auth_path),
        protected_paths=_coalesce_paths(user_settings.protected_paths),
        retry=user_settings.retry,
        codex_read_timeout_seconds=user_settings.codex_read_timeout_seconds,
        effort=user_settings.effort,
        context_reserve_tokens=user_settings.context_reserve_tokens,
        auto_compaction_enabled=user_settings.auto_compaction_enabled,
        auto_session_title=user_settings.auto_session_title,
        web_search=user_settings.web_search,
        wake_on_process_exit=user_settings.wake_on_process_exit,
        trusted_permission_mode=user_settings.trusted_permission_mode,
        codemode=user_settings.codemode,
        codemode_presentation=user_settings.codemode_presentation,
        subagents=user_settings.subagents,
        subagent_model=user_settings.subagent_model,
        mcp_servers=user_settings.mcp_servers,
        mcp_tool_exposure=user_settings.mcp_tool_exposure,
        openai_compatible=user_settings.openai_compatible,
        tui_images=user_settings.tui_images,
        tui_keybindings=user_settings.tui_keybindings or {},
        user_provider=user_provider,
        model_from_user=project_model is None and user_model is not None,
    )


def user_settings_path(*, home_dir: Path | None = None) -> Path:
    """Return the user (global) settings file path (``~/.wisp/settings.json``)."""

    home = home_dir if home_dir is not None else Path.home()
    return (home / ".wisp" / PROJECT_SETTINGS_FILENAME).expanduser()


def read_user_settings(*, home_dir: Path | None = None) -> WispSettings:
    """Read and strictly validate the user settings file.

    Args:
        home_dir (Path | None): User home override, primarily for isolated callers.

    Returns:
        WispSettings: Validated user settings, or empty defaults when missing.

    Raises:
        SettingsDocumentError: When an existing file cannot be read or validated.
    """

    return _load_settings_file_strict(
        user_settings_path(home_dir=home_dir),
        secure_permissions=True,
    )


def read_project_settings(
    project_dir: Path,
    *,
    trusted: bool,
    strict: bool = False,
) -> WispSettings:
    """Read the project settings layer, respecting project trust and user-only fields.

    Args:
        project_dir (Path): Project root containing ``.wisp/settings.json``.
        trusted (bool): Whether the project is trusted.
        strict (bool): When ``True``, raise ``SettingsDocumentError`` if an
            existing settings file is unreadable, malformed, or invalid.

    Returns:
        WispSettings: Project-owned settings when trusted, or empty settings otherwise.
    """

    if not trusted:
        return WispSettings()
    loader = _load_settings_file_strict if strict else _load_settings_file
    return loader(
        project_dir / PROJECT_SETTINGS_DIRNAME / PROJECT_SETTINGS_FILENAME,
        ignored_fields=_USER_ONLY_SETTINGS_FIELDS,
    )


def _format_settings_validation_error(exc: ValidationError) -> str:
    redacted = redact_validation_error_inputs(exc, field="mcp_servers")
    first_error = redacted.errors()[0] if redacted.errors() else None
    if first_error is None:
        return "invalid value"
    location = ".".join(str(part) for part in first_error.get("loc", ()))
    message = first_error.get("msg", "invalid value")
    return f"{location}: {message}" if location else str(message)


def merge_user_settings_document(
    data: Mapping[str, object],
    updates: Mapping[str, object],
    *,
    clear: Collection[str] = (),
) -> tuple[dict[str, object], WispSettings]:
    """Merge and validate safe user-level updates against a raw settings document."""

    update_keys = set(updates)
    clear_keys = set(clear)
    invalid_keys = (update_keys | clear_keys) - SAFE_EDITABLE_USER_SETTINGS_FIELDS
    if invalid_keys:
        joined = ", ".join(sorted(invalid_keys))
        raise ValueError(f"Settings cannot be updated for unsupported fields: {joined}")
    overlap = update_keys & clear_keys
    if overlap:
        joined = ", ".join(sorted(overlap))
        raise ValueError(f"Settings cannot both set and clear the same fields: {joined}")

    candidate = dict(data)
    for key in clear_keys:
        candidate.pop(key, None)
    for key, value in updates.items():
        if key == "retry" and isinstance(value, Mapping):
            existing = candidate.get("retry")
            merged_retry = dict(existing) if isinstance(existing, Mapping) else {}
            merged_retry.update(value)
            candidate["retry"] = merged_retry
        else:
            candidate[key] = value
    try:
        validated = WispSettings.model_validate(candidate)
    except ValidationError as exc:
        detail = _format_settings_validation_error(exc)
        raise SettingsDocumentError(f"Updated user settings are invalid ({detail})") from None
    if validated.retry is not None:
        try:
            RetryPolicy.model_validate(validated.retry.model_dump(exclude_none=True))
        except ValidationError as exc:
            first_error = exc.errors()[0] if exc.errors() else None
            message = first_error.get("msg", "invalid value") if first_error else "invalid value"
            raise SettingsDocumentError(
                f"Updated user settings are invalid (retry: {message})"
            ) from None
    return candidate, validated


def update_user_settings(
    updates: Mapping[str, object],
    *,
    clear: Collection[str] = (),
    home_dir: Path | None = None,
) -> WispSettings:
    """Atomically validate, merge, and persist safe user-level settings.

    Preserves unknown keys and read-only user settings (``mcp_servers``,
    ``session_dir``, ``auth_path``). Validates the merged candidate before
    replacing ``~/.wisp/settings.json``.

    Args:
        updates (Mapping[str, object]): Safe editable setting values to write.
        clear (Collection[str]): Safe editable setting keys to remove.
        home_dir (Path | None): User home override, primarily for isolated callers.

    Returns:
        WispSettings: The validated settings document persisted to disk.

    Raises:
        ValueError: If any key is unsupported or appears in both ``updates`` and ``clear``.
        SettingsDocumentError: If the existing file is corrupt/unreadable or the
            merged candidate fails validation.
        OSError: If the settings file or lock cannot be accessed.
    """

    update_keys = set(updates)
    clear_keys = set(clear)
    invalid_keys = (update_keys | clear_keys) - SAFE_EDITABLE_USER_SETTINGS_FIELDS
    if invalid_keys:
        joined = ", ".join(sorted(invalid_keys))
        raise ValueError(f"Settings cannot be updated for unsupported fields: {joined}")
    overlap = update_keys & clear_keys
    if overlap:
        joined = ", ".join(sorted(overlap))
        raise ValueError(f"Settings cannot both set and clear the same fields: {joined}")

    path = user_settings_path(home_dir=home_dir)
    with user_settings_lock(path):
        data = read_settings_document(path) or {}
        candidate, validated = merge_user_settings_document(data, updates, clear=clear)
        replace_settings_document(path, candidate)
        return validated


def persist_user_model_selection(
    provider: str,
    model: str | None,
    effort: str | None,
    *,
    home_dir: Path | None = None,
) -> None:
    """Persist the last successful TUI model selection as user defaults.

    ``None`` removes ``model`` or ``effort`` so provider defaults remain defaults
    rather than being copied into the settings file. The update is best-effort and
    preserves every unrelated user setting.
    """

    try_persist_user_model_selection(provider, model, effort, home_dir=home_dir)


def try_persist_user_model_selection(
    provider: str,
    model: str | None,
    effort: str | None,
    *,
    home_dir: Path | None = None,
) -> bool:
    """Save resolved model defaults without undoing an applied runtime change.

    Args:
        provider (str): Resolved provider identifier.
        model (str | None): Configured model, or None to retain provider defaults.
        effort (str | None): Resolved effort, or None to remove the saved override.
        home_dir (Path | None): User home override, primarily for isolated callers.

    Returns:
        bool: Whether the atomic settings update succeeded. Failures also warn;
        unreadable settings are preserved rather than replaced.
    """
    return _persist_user_settings(
        {"provider": provider, "model": model, "effort": effort},
        home_dir=home_dir,
        preference="model selection",
    )


def try_persist_user_subagents(enabled: bool, *, home_dir: Path | None = None) -> bool:
    """Save whether runs offer subagents, keeping every other user setting.

    Args:
        enabled (bool): Whether runs offer the `spawn_agent` tool.
        home_dir (Path | None): User home override, primarily for isolated callers.

    Returns:
        bool: Whether the atomic settings update succeeded. Failures also warn;
        unreadable settings are preserved rather than replaced.
    """
    return _persist_user_settings(
        {"subagents": enabled},
        home_dir=home_dir,
        preference="subagents setting",
    )


def try_persist_user_subagent_model(model: str | None, *, home_dir: Path | None = None) -> bool:
    """Save the model fresh subagents use, keeping every other user setting.

    Args:
        model (str | None): The model, or None to remove the saved choice.
        home_dir (Path | None): User home override, primarily for isolated callers.

    Returns:
        bool: Whether the atomic settings update succeeded. Failures also warn;
        unreadable settings are preserved rather than replaced.
    """
    return _persist_user_settings(
        {"subagent_model": model},
        home_dir=home_dir,
        preference="subagent model",
    )


def try_persist_user_codemode(
    codemode: bool | None,
    *,
    presentation: CodemodePresentation | None = None,
    home_dir: Path | None = None,
) -> bool:
    """Save the user's codemode setting, keeping every other user setting.

    Args:
        codemode (bool | None): True or False to always or never offer the tool, or
            None to remove the key so the automatic default applies.
        presentation (CodemodePresentation | None): Presentation to save, or None
            to preserve the saved presentation.
        home_dir (Path | None): User home override, primarily for isolated callers.

    Returns:
        bool: Whether the atomic settings update succeeded. Failures also warn;
        unreadable settings are preserved rather than replaced.
    """
    updates: dict[str, str | bool | None] = {"codemode": codemode}
    if presentation is not None:
        updates["codemode_presentation"] = presentation
    return _persist_user_settings(
        updates,
        home_dir=home_dir,
        preference="codemode setting",
    )


def _persist_user_settings(
    updates: Mapping[str, str | bool | None],
    *,
    home_dir: Path | None,
    preference: str,
) -> bool:
    """Safely read, update, and atomically replace the user settings file.

    A missing file is treated like an empty settings document. A file that cannot be
    read, or is not a JSON object, aborts the update: it may hold settings the user
    is part-way through editing (MCP servers and their secrets included), and
    replacing it would destroy them. Failures warn and do not affect the
    already-applied runtime configuration.
    """

    path = user_settings_path(home_dir=home_dir)
    try:
        with user_settings_lock(path):
            data = read_settings_document(path) or {}

            # A valid JSON object can still contain values rejected by WispSettings.
            # If those values survive this write, the next startup rejects the entire
            # file and loses the newly persisted selection. Remove only invalid
            # recognized top-level fields; preserve valid and unknown keys for
            # forward compatibility. `mcp_servers` is kept even when invalid: it
            # describes commands the user chose to run, and dropping it here would
            # silently delete them instead of letting the user fix one entry.
            try:
                WispSettings.model_validate(data)
            except ValidationError as exc:
                for error in exc.errors():
                    location = error.get("loc", ())
                    field = location[0] if location else None
                    if (
                        isinstance(field, str)
                        and field in WispSettings.model_fields
                        and field != "mcp_servers"
                    ):
                        data.pop(field, None)

            for key, value in updates.items():
                if value is None:
                    data.pop(key, None)
                else:
                    data[key] = value
            replace_settings_document(path, data)
    except (OSError, SettingsDocumentError) as exc:
        _warn(f"could not update settings file {path}, {preference} not persisted: {exc}")
        return False
    return True


class SettingsDocumentError(RuntimeError):
    """The user settings file could not be read or written safely."""


@contextmanager
def user_settings_lock(path: Path) -> Iterator[None]:
    """Serialize read-modify-write updates of one settings file across processes.

    The lock is a private sibling file (``settings.json.lock``). Readers do not take
    it; they always see either the old or the new file because writers replace the
    file atomically.

    Args:
        path (Path): The settings file being updated.

    Yields:
        None: While the exclusive lock is held.

    Raises:
        SettingsDocumentError: If the lock file is not a private regular file.
        OSError: If the parent directory or lock file cannot be created.
    """

    _ensure_private_directory(path.parent)
    lock_path = path.with_name(f"{path.name}.lock")
    flags = os.O_CREAT | os.O_RDWR | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(lock_path, flags, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise SettingsDocumentError(f"settings lock is not a private regular file: {lock_path}")
        if os.name == "posix":
            import fcntl

            os.fchmod(fd, 0o600)
            fcntl.flock(fd, fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(fd, fcntl.LOCK_UN)
        else:
            yield
    finally:
        os.close(fd)


def read_settings_document(path: Path) -> dict[str, object] | None:
    """Read a settings file as a raw JSON object, without validating its fields.

    Args:
        path (Path): Settings file to read.

    Returns:
        dict[str, object] | None: The parsed object, or None when the file is missing.

    Raises:
        SettingsDocumentError: If the file cannot be read, or is not a JSON object.
    """

    try:
        raw = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    except (OSError, UnicodeError) as exc:
        raise SettingsDocumentError(f"could not read {path}: {exc}") from exc
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise SettingsDocumentError(f"{path} is not valid JSON: {exc}") from exc
    if not isinstance(parsed, dict):
        raise SettingsDocumentError(f"{path} must contain a JSON object")
    return parsed


def replace_settings_document(path: Path, data: Mapping[str, object]) -> None:
    """Atomically replace a settings file with ``data``, privately and durably.

    Writes a uniquely named private temporary file beside ``path``, fsyncs it,
    renames it over ``path``, and fsyncs the directory, so a crash leaves either the
    old or the new file. Call it while holding :func:`user_settings_lock`.

    Args:
        path (Path): Settings file to replace.
        data (Mapping[str, object]): JSON-serializable settings object.

    Raises:
        OSError: If the file cannot be written or renamed; the old file is kept.
    """

    _ensure_private_directory(path.parent)
    payload = (json.dumps(data, indent=2, sort_keys=True) + "\n").encode("utf-8")
    temp_path = path.with_name(f".{path.name}.{uuid4().hex}.tmp")
    flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(temp_path, flags, 0o600)
    try:
        try:
            if os.name == "posix":
                os.fchmod(fd, 0o600)
            view = memoryview(payload)
            while view:
                written = os.write(fd, view)
                view = view[written:]
            os.fsync(fd)
        finally:
            os.close(fd)
        temp_path.replace(path)
    except BaseException:
        temp_path.unlink(missing_ok=True)
        raise
    if os.name == "posix":
        directory = os.open(path.parent, os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)


def _ensure_private_directory(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    if os.name == "posix":
        path.chmod(0o700)


def _load_settings_file_strict(
    path: Path,
    *,
    ignored_fields: frozenset[str] = frozenset(),
    secure_permissions: bool = False,
) -> WispSettings:
    """Read a reload candidate without falling back from malformed settings.

    Args:
        path (Path): File to read; a missing file contributes defaults.
        ignored_fields (frozenset[str]): Fields this layer cannot control.
        secure_permissions (bool): Require private permissions for the user file.

    Returns:
        WispSettings: Validated settings, without modifying the live configuration.

    Raises:
        SettingsDocumentError: When an existing file cannot be read or validated.
            Errors name the file but never include setting values.
    """
    try:
        if secure_permissions and os.name == "posix" and path.exists():
            path.chmod(0o600)
            path.parent.chmod(0o700)
        data = read_settings_document(path)
        if data is None:
            return WispSettings()
        return WispSettings.model_validate(
            {key: value for key, value in data.items() if key not in ignored_fields}
        )
    except (OSError, UnicodeError, SettingsDocumentError, ValidationError):
        raise SettingsDocumentError(
            f"Cannot reload invalid or unreadable settings: {path}"
        ) from None


def _load_settings_file(
    path: Path,
    *,
    ignored_fields: frozenset[str] = frozenset(),
    secure_permissions: bool = False,
) -> WispSettings:
    """Load one settings file, returning empty settings on any problem.

    A missing file is normal (returns empty settings silently). A file that exists
    but cannot be parsed or validated is a user error worth surfacing, so we warn on
    stderr and continue with empty settings rather than aborting startup.
    """

    if secure_permissions and os.name == "posix":
        try:
            path.chmod(0o600)
            path.parent.chmod(0o700)
        except FileNotFoundError:
            return WispSettings()
        except OSError as exc:
            _warn(f"could not secure settings file {path}: {exc}")
            return WispSettings()

    try:
        raw = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return WispSettings()
    except OSError as exc:
        _warn(f"could not read settings file {path}: {exc}")
        return WispSettings()

    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        _warn(f"ignoring malformed settings file {path}: {exc}")
        return WispSettings()

    if not isinstance(data, dict):
        _warn(f"ignoring settings file {path}: expected a JSON object")
        return WispSettings()

    # Project-owned policy fields are ignored before schema validation. An invalid
    # value for a field the project cannot control must not suppress otherwise-valid
    # provider, model, session, or auth settings from a trusted project.
    if ignored_fields:
        data = {key: value for key, value in data.items() if key not in ignored_fields}

    # Keybinding syntax and conflicts belong to the Rust frontend. Python validates
    # only the bounded transport shape. A bad presentation preference must not make
    # otherwise-valid runtime settings disappear, so drop this field independently.
    if data.get("tui_keybindings") is not None:
        try:
            _validate_tui_keybindings_map(data["tui_keybindings"])
        except ValueError as exc:
            _warn(f"ignoring invalid tui_keybindings in {path}: {exc}")
            data = dict(data)
            data.pop("tui_keybindings", None)

    try:
        return WispSettings.model_validate(data)
    except ValidationError as exc:
        _warn(f"ignoring invalid settings in {path}: {exc}")
        return WispSettings()


def _coalesce(*values: str | None) -> str | None:
    """Return the first value that is set and non-empty after stripping."""

    for value in values:
        if value and value.strip():
            return value.strip()
    return None


def _validate_tui_keybindings_map(value: Any) -> dict[str, list[str]]:
    """Validate the bounded JSON transport shape for Rust TUI keybindings.

    Args:
        value (Any): Unvalidated settings field; key semantics are checked by Rust.

    Returns:
        dict[str, list[str]]: A copied map suitable for the private launch snapshot.

    Raises:
        ValueError: If the shape, Unicode encoding, or transport bounds are invalid.
    """

    if not isinstance(value, dict):
        raise ValueError("expected an object mapping action names to key lists")
    if len(value) > _MAX_TUI_KEYBINDING_ACTIONS:
        raise ValueError(f"at most {_MAX_TUI_KEYBINDING_ACTIONS} actions are allowed")

    bindings: dict[str, list[str]] = {}
    for action, raw_chords in value.items():
        if not isinstance(action, str):
            raise ValueError("action names must be strings")
        if not isinstance(raw_chords, list):
            raise ValueError("each action's bindings must be a list")
        if len(raw_chords) > _MAX_TUI_KEYBINDINGS_PER_ACTION:
            raise ValueError(
                f"each action may contain at most {_MAX_TUI_KEYBINDINGS_PER_ACTION} keys"
            )
        chords: list[str] = []
        for chord in raw_chords:
            if not isinstance(chord, str):
                raise ValueError("each action's bindings must contain only strings")
            if len(chord) > _MAX_TUI_KEYBINDING_CHARS:
                raise ValueError(
                    f"each binding may contain at most {_MAX_TUI_KEYBINDING_CHARS} characters"
                )
            chords.append(chord)
        bindings[action] = chords

    try:
        serialized = json.dumps(
            bindings,
            ensure_ascii=False,
            separators=(",", ":"),
            sort_keys=True,
        ).encode("utf-8")
    except UnicodeEncodeError as exc:
        raise ValueError("bindings must contain valid Unicode") from exc
    if len(serialized) > _MAX_TUI_KEYBINDINGS_BYTES:
        raise ValueError(
            f"serialized bindings may use at most {_MAX_TUI_KEYBINDINGS_BYTES} UTF-8 bytes"
        )
    return bindings


validate_tui_keybindings_map = _validate_tui_keybindings_map


def _coalesce_paths(*values: list[str] | None) -> tuple[str, ...] | None:
    """Return the first list-valued setting that is present (empty list counts).

    Unlike scalar settings, an explicitly empty ``protected_paths: []`` is a
    meaningful choice — "protect nothing" — so it is *not* treated as unset. Only
    ``None`` (key absent) falls through to the next layer.
    """

    for value in values:
        if value is not None:
            return tuple(value)
    return None


def _warn(message: str) -> None:
    print(f"wisp: warning: {message}", file=sys.stderr)
