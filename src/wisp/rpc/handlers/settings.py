"""General user-settings inspection and mutation handlers for the RPC frontend."""

from __future__ import annotations

import logging
import os
from dataclasses import replace
from functools import partial
from pathlib import Path
from typing import cast

import anyio
from pydantic import ValidationError

from wisp.coding import CodingSession
from wisp.config.runtime import OPENAI_COMPATIBLE_CONFIG_ENV, WispConfig, default_auth_path
from wisp.config.settings import (
    USER_ONLY_SETTINGS_FIELDS,
    SettingsDocumentError,
    TuiImageProtocol,
    WispSettings,
    merge_user_settings_document,
    read_project_settings,
    read_settings_document,
    read_user_settings,
    resolve_settings_from_layers,
    update_user_settings,
    user_settings_path,
)
from wisp.events import (
    ReloadSettingName,
    RpcEffectiveSettingsValues,
    RpcOpenAICompatibleSettingsSnapshot,
    RpcRetrySettingsSnapshot,
    RpcSettingOverride,
    RpcSettingOverrideSource,
    RpcSettingsMcpServerSummary,
    RpcSettingsReported,
    RpcSettingsSnapshot,
    RpcUserSettingsValues,
)
from wisp.mcp.config import DEFAULT_MCP_TOOL_EXPOSURE, McpServerConfig
from wisp.openai_compatible import OpenAICompatibleSettings
from wisp.retry import RetryPolicy
from wisp.rpc.commands import (
    _UPDATE_SETTINGS_FIELDS,
    GetSettingsCommand,
    RpcOpenAICompatibleSettingsInput,
    RpcRetrySettingsInput,
    UpdateSettingsCommand,
)
from wisp.rpc.configuration import RpcProjectConfiguration, _RpcConfigureOverrides
from wisp.rpc.coordinator import _RpcRunningCommand
from wisp.rpc.handlers.mcp import rpc_mcp_server_launch
from wisp.rpc.handlers.reload import LIVE_RELOAD_FIELDS, RpcSettingsReloader
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter
from wisp.runtime.api import WispRuntime
from wisp.runtime.registry import UnknownProviderError
from wisp.sessions.jsonl import JsonlSessionStore

_logger = logging.getLogger(__name__)
_USER_ONLY_FIELD_NAMES = tuple(sorted(USER_ONLY_SETTINGS_FIELDS))


async def handle_rpc_get_settings_command(
    command: GetSettingsCommand,
    *,
    agent: CodingSession,
    runtime: WispRuntime,
    sessions: JsonlSessionStore,
    configure_overrides: _RpcConfigureOverrides,
    write_event: RpcEventWriter,
    project_configuration: RpcProjectConfiguration | None = None,
    settings_reloader: RpcSettingsReloader | None = None,
    home_dir: Path | None = None,
) -> None:
    """Inspect sanitized user settings, effective settings, and active overrides."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    try:
        snapshot = await _build_settings_snapshot(
            agent=agent,
            runtime=runtime,
            sessions=sessions,
            configure_overrides=configure_overrides,
            project_configuration=project_configuration,
            settings_reloader=settings_reloader,
            home_dir=home_dir,
        )
    except (OSError, SettingsDocumentError) as exc:
        lifecycle.fail(str(exc))
        return
    except Exception:  # noqa: BLE001 - inline command must never crash RPC host
        _logger.exception("get_settings failed")
        lifecycle.fail("Could not inspect settings")
        return
    write_event(RpcSettingsReported(command_id=lifecycle.command_id, settings=snapshot))
    lifecycle.finish()


async def handle_rpc_update_settings_command(
    command: UpdateSettingsCommand,
    *,
    running_command: _RpcRunningCommand | None,
    agent: CodingSession,
    runtime: WispRuntime,
    sessions: JsonlSessionStore,
    configure_overrides: _RpcConfigureOverrides,
    write_event: RpcEventWriter,
    project_configuration: RpcProjectConfiguration | None = None,
    settings_reloader: RpcSettingsReloader | None = None,
    home_dir: Path | None = None,
) -> None:
    """Atomically update safe user-level settings and apply live-reloadable changes."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if running_command is not None or agent.busy:
        lifecycle.fail("Settings updates are idle-only; wait for active work to finish")
        return
    if runtime.mcp_connecting:
        lifecycle.fail(
            "Settings unchanged: MCP servers are connecting. Wait for mcp.status.updated "
            "before retrying update_settings."
        )
        return

    try:
        updates, clear_keys = _extract_settings_mutation(command)
    except ValueError as exc:
        lifecycle.fail(str(exc))
        return

    changed_keys = tuple(sorted(set(updates) | set(clear_keys)))
    project_source = (
        settings_reloader.project if settings_reloader is not None else project_configuration
    )
    project_root = (
        project_source.project_context_root
        if project_source is not None
        else agent.project_context_root
    )
    project_trusted = project_source.trusted if project_source is not None else agent.trusted
    strict_project = (
        settings_reloader is not None and settings_reloader.project.config_overrides is not None
    )

    try:
        (
            existing_user_settings,
            preview_user_settings,
            project_settings,
        ) = await anyio.to_thread.run_sync(
            partial(
                _preview_settings_layers,
                updates=updates,
                clear_keys=clear_keys,
                home_dir=home_dir,
                project_root=project_root,
                project_trusted=project_trusted,
                strict_project=strict_project,
            )
        )
    except (OSError, SettingsDocumentError, ValueError) as exc:
        lifecycle.fail(str(exc))
        return
    except Exception:  # noqa: BLE001 - inline command must never crash RPC host
        _logger.exception("update_settings preview failed")
        lifecycle.fail("Could not validate updated user settings")
        return

    _ensure_startup_tui_snapshot(settings_reloader, existing_user_settings)

    try:
        pending_restart_provider, saved_overrides = _validate_live_candidate(
            updates=updates,
            preview_user_settings=preview_user_settings,
            project_settings=project_settings,
            changed_keys=changed_keys,
            agent=agent,
            runtime=runtime,
            configure_overrides=configure_overrides,
            settings_reloader=settings_reloader,
            command_id=lifecycle.command_id,
            home_dir=home_dir,
        )
    except (SettingsDocumentError, ValueError, UnknownProviderError) as exc:
        lifecycle.fail(str(exc))
        return
    except ValidationError as exc:
        first_error = exc.errors()[0] if exc.errors() else None
        message = first_error.get("msg", "invalid settings") if first_error else "invalid settings"
        lifecycle.fail(f"Updated settings could not be applied: {message}")
        return
    except Exception:  # noqa: BLE001 - inline command must never crash RPC host
        _logger.exception("update_settings live validation failed")
        lifecycle.fail("Could not validate updated settings against active runtime")
        return

    try:
        persisted = await anyio.to_thread.run_sync(
            partial(update_user_settings, updates, clear=clear_keys, home_dir=home_dir),
        )
    except (OSError, SettingsDocumentError, ValueError) as exc:
        _restore_all_session_overrides(configure_overrides, settings_reloader, saved_overrides)
        lifecycle.fail(str(exc))
        return
    except Exception:  # noqa: BLE001 - inline command must never crash RPC host
        _restore_all_session_overrides(configure_overrides, settings_reloader, saved_overrides)
        _logger.exception("update_settings persistence failed")
        lifecycle.fail("Could not update user settings")
        return

    try:
        applied, restart_required = await _apply_persisted_update(
            changed_keys=changed_keys,
            persisted=persisted,
            pending_restart_provider=pending_restart_provider,
            saved_overrides=saved_overrides,
            agent=agent,
            runtime=runtime,
            configure_overrides=configure_overrides,
            settings_reloader=settings_reloader,
            command_id=lifecycle.command_id,
            home_dir=home_dir,
        )
    except (SettingsDocumentError, ValueError, UnknownProviderError, ValidationError) as exc:
        lifecycle.fail(str(exc))
        return
    except Exception:  # noqa: BLE001 - inline command must never crash RPC host
        _logger.exception("update_settings live reload failed")
        lifecycle.fail("Settings updated on disk, but live reload failed")
        return

    try:
        snapshot = await _build_settings_snapshot(
            agent=agent,
            runtime=runtime,
            sessions=sessions,
            configure_overrides=configure_overrides,
            project_configuration=project_configuration,
            settings_reloader=settings_reloader,
            home_dir=home_dir,
            applied=applied,
            restart_required=restart_required,
        )
    except (OSError, SettingsDocumentError) as exc:
        lifecycle.fail(str(exc))
        return
    except Exception:  # noqa: BLE001 - inline command must never crash RPC host
        _logger.exception("update_settings snapshot failed")
        lifecycle.fail("Settings updated, but could not refresh settings snapshot")
        return

    write_event(RpcSettingsReported(command_id=lifecycle.command_id, settings=snapshot))
    lifecycle.finish()


def _preview_settings_layers(
    *,
    updates: dict[str, object],
    clear_keys: tuple[str, ...],
    home_dir: Path | None,
    project_root: Path | None,
    project_trusted: bool,
    strict_project: bool = False,
) -> tuple[WispSettings, WispSettings, WispSettings]:
    path = user_settings_path(home_dir=home_dir)
    existing_user_settings = read_user_settings(home_dir=home_dir)
    raw = read_settings_document(path) or {}
    _, preview_user_settings = merge_user_settings_document(raw, updates, clear=clear_keys)
    project_settings = (
        read_project_settings(project_root, trusted=project_trusted, strict=strict_project)
        if project_root is not None
        else WispSettings()
    )
    return existing_user_settings, preview_user_settings, project_settings


def _ensure_startup_tui_snapshot(
    settings_reloader: RpcSettingsReloader | None,
    user_settings: WispSettings,
) -> None:
    if settings_reloader is None or settings_reloader.has_startup_tui_snapshot:
        return
    settings_reloader.startup_tui_images = user_settings.tui_images
    if settings_reloader.startup_keybindings is not None:
        settings_reloader.startup_tui_keybindings = {
            action: list(chords) for action, chords in settings_reloader.startup_keybindings.items()
        }
    elif user_settings.tui_keybindings is not None:
        settings_reloader.startup_tui_keybindings = {
            action: list(chords) for action, chords in user_settings.tui_keybindings.items()
        }
    else:
        settings_reloader.startup_tui_keybindings = {}
    settings_reloader.has_startup_tui_snapshot = True


def _snapshot_all_session_overrides(
    configure_overrides: _RpcConfigureOverrides,
    settings_reloader: RpcSettingsReloader | None,
) -> tuple[_RpcConfigureOverrides, _RpcConfigureOverrides | None]:
    reloader_snapshot = (
        replace(settings_reloader.project.configure_overrides)
        if settings_reloader is not None
        and settings_reloader.project.configure_overrides is not configure_overrides
        else None
    )
    return replace(configure_overrides), reloader_snapshot


def _clear_all_session_overrides(
    configure_overrides: _RpcConfigureOverrides,
    settings_reloader: RpcSettingsReloader | None,
    changed_keys: tuple[str, ...],
) -> None:
    _clear_matching_session_overrides(configure_overrides, changed_keys)
    if (
        settings_reloader is not None
        and settings_reloader.project.configure_overrides is not configure_overrides
    ):
        _clear_matching_session_overrides(
            settings_reloader.project.configure_overrides, changed_keys
        )


def _restore_all_session_overrides(
    configure_overrides: _RpcConfigureOverrides,
    settings_reloader: RpcSettingsReloader | None,
    saved: tuple[_RpcConfigureOverrides, _RpcConfigureOverrides | None],
) -> None:
    primary_saved, reloader_saved = saved
    _restore_session_overrides(configure_overrides, primary_saved)
    if (
        reloader_saved is not None
        and settings_reloader is not None
        and settings_reloader.project.configure_overrides is not configure_overrides
    ):
        _restore_session_overrides(settings_reloader.project.configure_overrides, reloader_saved)


def _validate_live_candidate(
    *,
    updates: dict[str, object],
    preview_user_settings: WispSettings,
    project_settings: WispSettings,
    changed_keys: tuple[str, ...],
    agent: CodingSession,
    runtime: WispRuntime,
    configure_overrides: _RpcConfigureOverrides,
    settings_reloader: RpcSettingsReloader | None,
    command_id: str,
    home_dir: Path | None = None,
) -> tuple[bool, tuple[_RpcConfigureOverrides, _RpcConfigureOverrides | None]]:
    saved_overrides = _snapshot_all_session_overrides(configure_overrides, settings_reloader)
    if settings_reloader is None or settings_reloader.project.config_overrides is None:
        raw_provider = updates.get("provider")
        if isinstance(raw_provider, str) and not runtime.providers.is_registered(raw_provider):
            endpoint = preview_user_settings.openai_compatible
            if endpoint is not None and endpoint.provider_name == raw_provider:
                return True, saved_overrides
            raise UnknownProviderError(raw_provider)
        return False, saved_overrides

    project = settings_reloader.project
    overrides = project.config_overrides
    assert overrides is not None
    preview_resolved = resolve_settings_from_layers(
        user_settings=preview_user_settings,
        project_settings=project_settings,
    )
    candidate_config = overrides.build(
        trusted=project.trusted,
        project_dir=project.project_context_root,
        settings=preview_resolved,
    )
    _clear_all_session_overrides(configure_overrides, settings_reloader, changed_keys)
    try:
        plan = settings_reloader.prepare_candidate(
            agent=agent,
            runtime=runtime,
            config=candidate_config,
            settings=preview_resolved,
            command_id=command_id,
            home_dir=home_dir,
            effective_mcp_servers=runtime.mcp_server_configs,
        )
        if isinstance(raw_effort := updates.get("effort"), str):
            target_provider = plan.configuration.provider
            effective_model = plan.configuration.model or target_provider.default_model
            if (
                effective_model is not None
                and runtime.models.knows_model(target_provider.name, effective_model)
                and not runtime.models.supports_effort(
                    target_provider.name,
                    effective_model,
                    raw_effort,
                )
            ):
                raise ValueError(
                    f"Unsupported reasoning effort for {effective_model}: {raw_effort}"
                )
    except UnknownProviderError as exc:
        _restore_all_session_overrides(configure_overrides, settings_reloader, saved_overrides)
        endpoint = candidate_config.openai_compatible
        if endpoint is not None and endpoint.provider_name == exc.name:
            return True, saved_overrides
        raise
    except Exception:
        _restore_all_session_overrides(configure_overrides, settings_reloader, saved_overrides)
        raise
    return False, saved_overrides


async def _apply_persisted_update(
    *,
    changed_keys: tuple[str, ...],
    persisted: WispSettings,
    pending_restart_provider: bool,
    saved_overrides: tuple[_RpcConfigureOverrides, _RpcConfigureOverrides | None],
    agent: CodingSession,
    runtime: WispRuntime,
    configure_overrides: _RpcConfigureOverrides,
    settings_reloader: RpcSettingsReloader | None,
    command_id: str,
    home_dir: Path | None,
) -> tuple[tuple[ReloadSettingName, ...], tuple[ReloadSettingName, ...]]:
    if (
        settings_reloader is None
        or settings_reloader.project.config_overrides is None
        or pending_restart_provider
    ):
        restart = _compute_restart_required(
            changed_keys=changed_keys,
            persisted=persisted,
            report_restart_fields=set(changed_keys),
            settings_reloader=settings_reloader,
            treat_non_live_as_restart=True,
        )
        return (), restart

    try:
        report = await settings_reloader.reload(
            agent=agent,
            runtime=runtime,
            command_id=command_id,
            home_dir=home_dir,
        )
    except Exception:
        _restore_all_session_overrides(configure_overrides, settings_reloader, saved_overrides)
        raise

    applied = tuple(field for field in report.applied if field in changed_keys)
    normalized_report_restart = {
        "retry" if field == "retry_policy" else field for field in report.restart_required
    }
    restart = _compute_restart_required(
        changed_keys=changed_keys,
        persisted=persisted,
        report_restart_fields=normalized_report_restart,
        settings_reloader=settings_reloader,
        treat_non_live_as_restart=False,
    )
    return applied, restart


def _compute_restart_required(
    *,
    changed_keys: tuple[str, ...],
    persisted: WispSettings,
    report_restart_fields: set[str],
    settings_reloader: RpcSettingsReloader | None,
    treat_non_live_as_restart: bool,
) -> tuple[ReloadSettingName, ...]:
    restart: list[ReloadSettingName] = []
    for field in changed_keys:
        if field == "tui_images":
            if _parse_tui_images_env(os.environ.get("WISP_TUI_IMAGES")) is not None:
                continue
            if settings_reloader is not None and settings_reloader.has_startup_tui_snapshot:
                if persisted.tui_images != settings_reloader.startup_tui_images:
                    restart.append(field)
            else:
                restart.append(field)
        elif field == "tui_keybindings":
            if settings_reloader is not None and settings_reloader.has_startup_tui_snapshot:
                if (persisted.tui_keybindings or {}) != (
                    settings_reloader.startup_tui_keybindings or {}
                ):
                    restart.append(field)
            else:
                restart.append(field)
        elif field in report_restart_fields or (
            treat_non_live_as_restart and field not in LIVE_RELOAD_FIELDS
        ):
            restart.append(field)
    return tuple(restart)


def _extract_settings_mutation(
    command: UpdateSettingsCommand,
) -> tuple[dict[str, object], tuple[str, ...]]:
    updates: dict[str, object] = {}
    for field in _UPDATE_SETTINGS_FIELDS:
        value = getattr(command, field)
        if value is None:
            continue
        if field == "protected_paths":
            updates[field] = list(cast(tuple[str, ...], value))
        elif field == "retry":
            retry_input = cast(RpcRetrySettingsInput, value)
            updates[field] = retry_input.model_dump(exclude_none=True)
        elif field == "openai_compatible":
            endpoint_input = cast(RpcOpenAICompatibleSettingsInput, value)
            try:
                validated = OpenAICompatibleSettings.model_validate(
                    endpoint_input.model_dump(mode="python")
                )
            except ValidationError as exc:
                first = exc.errors()[0] if exc.errors() else None
                message = first.get("msg", "invalid endpoint settings") if first else "invalid"
                raise ValueError(f"Invalid openai_compatible settings: {message}") from None
            updates[field] = validated.model_dump(mode="json", exclude_none=True)
        elif field == "tui_keybindings":
            bindings = cast(dict[str, tuple[str, ...]], value)
            updates[field] = {action: list(chords) for action, chords in sorted(bindings.items())}
        else:
            updates[field] = value
    clear_keys = command.clear or ()
    return updates, clear_keys


def _clear_matching_session_overrides(
    overrides: _RpcConfigureOverrides,
    changed_keys: tuple[str, ...],
) -> None:
    keys = set(changed_keys)
    if "provider" in keys:
        overrides.provider = None
    if "model" in keys or "provider" in keys:
        overrides.model = None
        overrides.has_model = False
    if "effort" in keys or "provider" in keys:
        overrides.effort = None
        overrides.has_effort = False
    if "auto_compaction_enabled" in keys:
        overrides.auto_compaction_enabled = None
        overrides.has_auto_compaction_enabled = False
    if "web_search" in keys:
        overrides.web_search = None
    if "codemode" in keys:
        overrides.codemode = None
        overrides.has_codemode = False
    if "codemode_presentation" in keys:
        overrides.codemode_presentation = None
    if "subagents" in keys:
        overrides.subagents = None
    if "subagent_model" in keys:
        overrides.subagent_model = None
        overrides.has_subagent_model = False


def _restore_session_overrides(
    target: _RpcConfigureOverrides,
    snapshot: _RpcConfigureOverrides,
) -> None:
    for field_name in snapshot.__dataclass_fields__:
        setattr(target, field_name, getattr(snapshot, field_name))


async def _build_settings_snapshot(
    *,
    agent: CodingSession,
    runtime: WispRuntime,
    sessions: JsonlSessionStore,
    configure_overrides: _RpcConfigureOverrides,
    project_configuration: RpcProjectConfiguration | None,
    settings_reloader: RpcSettingsReloader | None,
    home_dir: Path | None,
    applied: tuple[ReloadSettingName, ...] = (),
    restart_required: tuple[ReloadSettingName, ...] = (),
) -> RpcSettingsSnapshot:
    project_root = (
        project_configuration.project_context_root
        if project_configuration is not None
        else agent.project_context_root
    )
    project_trusted = (
        project_configuration.trusted if project_configuration is not None else agent.trusted
    )

    def load_layers() -> tuple[Path, WispSettings, WispSettings]:
        path = user_settings_path(home_dir=home_dir)
        user_layer = read_user_settings(home_dir=home_dir)
        project_layer = (
            read_project_settings(project_root, trusted=project_trusted)
            if project_root is not None
            else WispSettings()
        )
        return path, user_layer, project_layer

    settings_path, user_settings, project_settings = await anyio.to_thread.run_sync(
        load_layers,
        abandon_on_cancel=True,
    )
    _ensure_startup_tui_snapshot(settings_reloader, user_settings)
    user_values = _build_user_values(user_settings)
    effective_values = _build_effective_values(
        agent=agent,
        runtime=runtime,
        sessions=sessions,
        user_settings=user_settings,
        project_configuration=project_configuration,
        settings_reloader=settings_reloader,
    )
    overrides = _compute_overrides(
        configure_overrides=configure_overrides,
        project_configuration=project_configuration,
        project_settings=project_settings,
    )
    return RpcSettingsSnapshot(
        settings_path=settings_path,
        user_only_fields=_USER_ONLY_FIELD_NAMES,
        user=user_values,
        effective=effective_values,
        overrides=overrides,
        applied=applied,
        restart_required=restart_required,
    )


def _build_user_values(settings: WispSettings) -> RpcUserSettingsValues:
    return RpcUserSettingsValues(
        provider=settings.provider,
        model=settings.model,
        effort=settings.effort,
        session_dir=settings.session_dir,
        auth_path=settings.auth_path,
        protected_paths=(
            tuple(settings.protected_paths) if settings.protected_paths is not None else None
        ),
        retry=(
            RpcRetrySettingsSnapshot(
                max_retries=settings.retry.max_retries,
                base_delay_seconds=settings.retry.base_delay_seconds,
                max_delay_seconds=settings.retry.max_delay_seconds,
            )
            if settings.retry is not None
            else None
        ),
        codex_read_timeout_seconds=settings.codex_read_timeout_seconds,
        context_reserve_tokens=settings.context_reserve_tokens,
        auto_compaction_enabled=settings.auto_compaction_enabled,
        auto_session_title=settings.auto_session_title,
        web_search=settings.web_search,
        wake_on_process_exit=settings.wake_on_process_exit,
        codemode=settings.codemode,
        codemode_presentation=settings.codemode_presentation,
        subagents=settings.subagents,
        subagent_model=settings.subagent_model,
        mcp_servers=_mcp_server_summaries(settings.mcp_servers or ()),
        mcp_tool_exposure=settings.mcp_tool_exposure,
        openai_compatible=_openai_compatible_snapshot(settings.openai_compatible),
        tui_images=settings.tui_images,
        tui_keybindings=(
            {action: tuple(chords) for action, chords in sorted(settings.tui_keybindings.items())}
            if settings.tui_keybindings is not None
            else None
        ),
    )


def _build_effective_values(
    *,
    agent: CodingSession,
    runtime: WispRuntime,
    sessions: JsonlSessionStore,
    user_settings: WispSettings,
    project_configuration: RpcProjectConfiguration | None,
    settings_reloader: RpcSettingsReloader | None,
) -> RpcEffectiveSettingsValues:
    active_config = (
        project_configuration.active_config if project_configuration is not None else None
    )
    configuration = agent.configuration
    retry_policy = active_config.retry_policy if active_config is not None else RetryPolicy()
    session_dir = active_config.session_dir if active_config is not None else sessions.root
    if active_config is not None:
        auth_path = active_config.auth_path
    elif runtime.auth_store is not None:
        auth_path = runtime.auth_store.path
    else:
        auth_path = default_auth_path()
    if (
        settings_reloader is not None
        and settings_reloader.has_startup_tui_snapshot
        and settings_reloader.startup_tui_keybindings is not None
    ):
        startup_keybindings = settings_reloader.startup_tui_keybindings
    elif settings_reloader is not None and settings_reloader.startup_keybindings is not None:
        startup_keybindings = settings_reloader.startup_keybindings
    else:
        startup_keybindings = user_settings.tui_keybindings or {}

    env_tui_images = _parse_tui_images_env(os.environ.get("WISP_TUI_IMAGES"))
    if env_tui_images is not None:
        effective_tui_images: TuiImageProtocol | None = env_tui_images
    elif settings_reloader is not None and settings_reloader.has_startup_tui_snapshot:
        effective_tui_images = settings_reloader.startup_tui_images
    else:
        effective_tui_images = user_settings.tui_images

    return RpcEffectiveSettingsValues(
        provider=configuration.provider.name,
        model=configuration.model,
        effort=configuration.effort,
        session_dir=session_dir.as_posix(),
        auth_path=auth_path.as_posix(),
        protected_paths=agent.tool_context.protected_paths,
        retry=RpcRetrySettingsSnapshot(
            max_retries=retry_policy.max_retries,
            base_delay_seconds=retry_policy.base_delay_seconds,
            max_delay_seconds=retry_policy.max_delay_seconds,
        ),
        codex_read_timeout_seconds=(
            active_config.codex_read_timeout_seconds
            if active_config is not None
            else WispConfig().codex_read_timeout_seconds
        ),
        context_reserve_tokens=configuration.context_reserve_tokens,
        auto_compaction_enabled=configuration.auto_compaction_enabled,
        auto_session_title=active_config.auto_session_title if active_config is not None else False,
        web_search=configuration.web_search,
        wake_on_process_exit=(
            active_config.wake_on_process_exit if active_config is not None else None
        ),
        codemode=agent.codemode,
        codemode_presentation=agent.codemode_presentation,
        subagents=agent.subagents,
        subagent_model=agent.subagent_model,
        mcp_servers=_mcp_server_summaries(runtime.mcp_server_configs),
        mcp_tool_exposure=(
            active_config.mcp_tool_exposure
            if active_config is not None
            else DEFAULT_MCP_TOOL_EXPOSURE
        ),
        openai_compatible=_openai_compatible_snapshot(
            active_config.openai_compatible if active_config is not None else None
        ),
        tui_images=effective_tui_images,
        tui_keybindings={
            action: tuple(chords) for action, chords in sorted(startup_keybindings.items())
        },
    )


def _mcp_server_summaries(
    servers: tuple[McpServerConfig, ...],
) -> tuple[RpcSettingsMcpServerSummary, ...]:
    return tuple(
        RpcSettingsMcpServerSummary(
            name=server.name,
            enabled=server.enabled,
            launch=rpc_mcp_server_launch(server),
        )
        for server in sorted(servers, key=lambda item: item.name)
    )


def _openai_compatible_snapshot(
    value: OpenAICompatibleSettings | None,
) -> RpcOpenAICompatibleSettingsSnapshot | None:
    if value is None:
        return None
    return RpcOpenAICompatibleSettingsSnapshot(
        provider_name=value.provider_name,
        base_url=value.base_url,
        default_model=value.default_model,
        requires_api_key=value.requires_api_key,
        ca_bundle=value.ca_bundle.as_posix() if value.ca_bundle is not None else None,
    )


_TUI_IMAGES_ENV_MAP: dict[str, TuiImageProtocol] = {
    "auto": "auto",
    "kitty-unicode": "kitty-unicode",
    "kitty-u1": "kitty-unicode",
    "kitty_unicode": "kitty-unicode",
    "kitty_u1": "kitty-unicode",
    "kitty": "kitty",
    "iterm2": "iterm2",
    "iterm": "iterm2",
    "sixel": "sixel",
    "halfblock": "halfblock",
    "half-block": "halfblock",
    "half_block": "halfblock",
    "unicode": "halfblock",
}


def _parse_tui_images_env(raw: str | None) -> TuiImageProtocol | None:
    if raw is None:
        return None
    return _TUI_IMAGES_ENV_MAP.get(raw.strip().lower())


def _has_non_empty_env(name: str) -> bool:
    value = os.environ.get(name)
    return bool(value and value.strip())


_PROJECT_STRING_OVERRIDE_FIELDS: tuple[str, ...] = (
    "provider",
    "model",
    "session_dir",
    "auth_path",
)
_CLI_OVERRIDE_FIELDS: tuple[str, ...] = (
    "provider",
    "model",
    "effort",
    "session_dir",
    "auth_path",
)
_ENV_NON_EMPTY_OVERRIDES: tuple[tuple[str, str], ...] = (
    ("provider", "WISP_PROVIDER"),
    ("model", "WISP_MODEL"),
    ("effort", "WISP_EFFORT"),
    ("codex_read_timeout_seconds", "WISP_CODEX_READ_TIMEOUT_SECONDS"),
    ("context_reserve_tokens", "WISP_CONTEXT_RESERVE_TOKENS"),
    ("subagent_model", "WISP_SUBAGENT_MODEL"),
    ("openai_compatible", OPENAI_COMPATIBLE_CONFIG_ENV),
)
_ENV_PRESENCE_OVERRIDES: tuple[tuple[str, str], ...] = (
    ("session_dir", "WISP_SESSION_DIR"),
    ("auth_path", "WISP_AUTH_FILE"),
    ("auto_compaction_enabled", "WISP_AUTO_COMPACTION"),
    ("auto_session_title", "WISP_AUTO_SESSION_TITLE"),
    ("web_search", "WISP_WEB_SEARCH"),
    ("wake_on_process_exit", "WISP_WAKE_ON_PROCESS_EXIT"),
    ("codemode", "WISP_CODEMODE"),
    ("codemode_presentation", "WISP_CODEMODE_PRESENTATION"),
    ("subagents", "WISP_SUBAGENTS"),
    ("mcp_tool_exposure", "WISP_MCP_TOOL_EXPOSURE"),
)
_RETRY_ENV_VARS: tuple[str, ...] = (
    "WISP_RETRY_MAX_RETRIES",
    "WISP_RETRY_BASE_DELAY_SECONDS",
    "WISP_RETRY_MAX_DELAY_SECONDS",
)


def _compute_overrides(
    *,
    configure_overrides: _RpcConfigureOverrides,
    project_configuration: RpcProjectConfiguration | None,
    project_settings: WispSettings,
) -> tuple[RpcSettingOverride, ...]:
    sources: dict[str, RpcSettingOverrideSource] = {}

    for field_name in _PROJECT_STRING_OVERRIDE_FIELDS:
        raw_value = getattr(project_settings, field_name)
        if isinstance(raw_value, str) and raw_value.strip():
            sources[field_name] = "project"

    for field_name, env_name in _ENV_NON_EMPTY_OVERRIDES:
        if _has_non_empty_env(env_name):
            sources[field_name] = "env"
    for field_name, env_name in _ENV_PRESENCE_OVERRIDES:
        if os.environ.get(env_name) is not None and (
            field_name not in {"session_dir", "auth_path"} or bool(os.environ.get(env_name))
        ):
            sources[field_name] = "env"
    if _parse_tui_images_env(os.environ.get("WISP_TUI_IMAGES")) is not None:
        sources["tui_images"] = "env"
    if any(_has_non_empty_env(env_name) for env_name in _RETRY_ENV_VARS):
        sources["retry"] = "env"

    cli_overrides = (
        project_configuration.config_overrides if project_configuration is not None else None
    )
    if cli_overrides is not None:
        for field_name in _CLI_OVERRIDE_FIELDS:
            if getattr(cli_overrides, field_name) is not None:
                sources[field_name] = "cli"

    for field_name in _session_override_fields(configure_overrides):
        sources[field_name] = "session"

    return tuple(
        RpcSettingOverride(field=field_name, source=sources[field_name])
        for field_name in sorted(sources)
    )


def _session_override_fields(configure_overrides: _RpcConfigureOverrides) -> tuple[str, ...]:
    checks: tuple[tuple[str, bool], ...] = (
        ("provider", configure_overrides.provider is not None),
        ("model", configure_overrides.has_model),
        ("effort", configure_overrides.has_effort),
        ("auto_compaction_enabled", configure_overrides.has_auto_compaction_enabled),
        ("web_search", configure_overrides.web_search is not None),
        ("codemode", configure_overrides.has_codemode),
        ("codemode_presentation", configure_overrides.codemode_presentation is not None),
        ("subagents", configure_overrides.subagents is not None),
        ("subagent_model", configure_overrides.has_subagent_model),
    )
    return tuple(field_name for field_name, active in checks if active)


__all__ = [
    "handle_rpc_get_settings_command",
    "handle_rpc_update_settings_command",
]
