"""Typed events emitted by the Wisp agent core.

This package is the public import surface for every event model: import from
``wisp.events`` rather than from the lifecycle submodules. The submodules group
models by the runtime stage that produces them:

- ``_base``: the ``WispEvent`` envelope and shared literal vocabularies
- ``run``: agent run, turn, and streamed assistant-message events
- ``usage``: token usage, cost, context budget, and compaction events
- ``tools``: tool call, approval, trust, and tool-result events
- ``sessions``: persisted-session, transcript, session-tree, and queue events
- ``rpc``: RPC command lifecycle, backend state, catalog, and project-file reports
- ``errors``: the terminal ``ErrorEvent`` and the non-fatal ``WarningEvent``

``KnownWispEvent`` is the discriminated union the live RPC protocol bundle is
generated from; its member order is part of the generated schema and must stay
stable.
"""

from __future__ import annotations

from typing import Annotated

from pydantic import Field, TypeAdapter
from typing_extensions import TypeAliasType

from wisp.events._base import (
    CompactionReason,
    EndedProcessState,
    FinishReason,
    ImageMediaType,
    ImagePart,
    JsonObject,
    ManagedProcessState,
    MessageRole,
    QueueKind,
    QueueMode,
    RetryReason,
    RunOutcome,
    ToolCallSnapshot,
    ToolPresentationStatus,
    WispEvent,
    _MessageOriginEvent,
    utc_now,
)
from wisp.events.errors import ErrorEvent, WarningEvent
from wisp.events.rpc import (
    DEFAULT_AGENT_MODE,
    MAX_GIT_DIFF_FILE_EDITS,
    MAX_RPC_CONNECTION_LABEL_CHARS,
    MAX_RPC_CONNECTION_METHODS,
    MAX_RPC_CONNECTION_PROVIDERS,
    MAX_RPC_DEVICE_CODE_ATTEMPTS,
    MAX_RPC_DEVICE_CODE_CHARS,
    MAX_RPC_DEVICE_CODE_URI_CHARS,
    MAX_RPC_MODEL_CATALOG_EFFORT_LEVELS,
    MAX_RPC_MODEL_CATALOG_MODELS,
    MAX_RPC_MODEL_CATALOG_MODELS_PER_PROVIDER,
    MAX_RPC_MODEL_CATALOG_PROVIDERS,
    MAX_RPC_MODEL_DISPLAY_CHARS,
    MAX_RPC_MODEL_EFFORT_CHARS,
    MAX_RPC_MODEL_ID_CHARS,
    MAX_RPC_OAUTH_EXPIRY_CHARS,
    MAX_RPC_PROVIDER_ID_CHARS,
    MAX_STARTUP_HISTORY_PREVIEW_LINE_CHARS,
    MAX_STARTUP_HISTORY_PREVIEW_LINES,
    AgentMode,
    BackgroundProcess,
    CodemodePresentation,
    CodemodeSetting,
    CodemodeState,
    CodingSessionState,
    McpStatusUpdated,
    PermissionMode,
    PermissionState,
    PluginsCatalogUpdated,
    ProjectFilesInvalidated,
    ReloadSettingName,
    RpcCodemodeReported,
    RpcCommandArgument,
    RpcCommandDescriptor,
    RpcCommandFinished,
    RpcCommandsReported,
    RpcCommandStarted,
    RpcConnectionCatalogReported,
    RpcConnectionCatalogSnapshot,
    RpcConnectionMethodSnapshot,
    RpcConnectionProviderSnapshot,
    RpcDeviceCodeProgressReported,
    RpcDeviceCodeReported,
    RpcEffectiveSettingsValues,
    RpcGitDiffEdit,
    RpcGitDiffFile,
    RpcGitDiffReported,
    RpcInstalledPluginSummary,
    RpcMarketplacePluginEntry,
    RpcMcpHeaderFrom,
    RpcMcpLoginStarted,
    RpcMcpServerLaunch,
    RpcMcpServerPreview,
    RpcMcpServerSnapshot,
    RpcMcpSnippetPreviewed,
    RpcMcpStatusReported,
    RpcMcpStatusSnapshot,
    RpcModelCatalogEntry,
    RpcModelCatalogReported,
    RpcModelCatalogSnapshot,
    RpcModelEffort,
    RpcModelId,
    RpcModelProviderSnapshot,
    RpcModelSelectionSnapshot,
    RpcOpenAICompatibleSettingsSnapshot,
    RpcPendingProjectMarketplace,
    RpcPendingProjectPlugin,
    RpcPermissionsReported,
    RpcPluginCommandEntry,
    RpcPluginDiagnostic,
    RpcPluginMarketplaceSummary,
    RpcPluginMcpServerSummary,
    RpcPluginsReported,
    RpcPluginsSnapshot,
    RpcProcessesReported,
    RpcProcessOutputChunk,
    RpcProcessOutputReported,
    RpcProcessSnapshot,
    RpcProjectFile,
    RpcProjectFilesReported,
    RpcProviderId,
    RpcRetrySettingsSnapshot,
    RpcSettingOverride,
    RpcSettingOverrideSource,
    RpcSettingsMcpServerSummary,
    RpcSettingsReloaded,
    RpcSettingsReported,
    RpcSettingsSnapshot,
    RpcShellCompleted,
    RpcShellProgress,
    RpcSkillCatalogEntry,
    RpcSkillCatalogSnapshot,
    RpcSkillDiagnostic,
    RpcSkillsReported,
    RpcStartupHistoryPreview,
    RpcStateReported,
    RpcStateSnapshot,
    RpcSubagentsReported,
    RpcTrustReported,
    RpcUpdateInstalled,
    RpcUpdateStatusReported,
    RpcUserSettingsValues,
    RpcWorkspaceReported,
    SkillCatalogUpdated,
    SubagentKind,
    SubagentKindName,
    SubagentsState,
    TrustState,
    TuiImageProtocol,
    UpdateStatusSnapshot,
)
from wisp.events.run import (
    AgentCompleted,
    AgentStarted,
    MessageCompleted,
    MessageDelta,
    MessageStarted,
    ModelProviderAutoSwitched,
    ProviderRetrying,
    RunSetup,
    TurnCompleted,
    TurnStarted,
    WebSearchPerformed,
    WebSearchSource,
)
from wisp.events.sessions import (
    QueueItemsRemoved,
    QueueMessageInjected,
    QueueUpdated,
    RpcMessageSnapshot,
    RpcMessagesReported,
    RpcMessageToolCallSnapshot,
    RpcMessageToolResultSnapshot,
    RpcSessionCloned,
    RpcSessionDeleted,
    RpcSessionForked,
    RpcSessionNameChanged,
    RpcSessionSelected,
    RpcSessionsReported,
    RpcSessionSummary,
    RpcSessionTreeNavigated,
    RpcSessionTreeNode,
    RpcSessionTreeReported,
    RpcSessionTreeUnreverted,
    RpcSkillInvocationSnapshot,
    SessionDirectoryChanged,
    SessionSaved,
    SkillInvoked,
    _RpcSessionDerived,
)
from wisp.events.tools import (
    MAX_EDIT_LINE,
    MAX_EDIT_LOCATIONS,
    MAX_NESTED_CALLS,
    MAX_TOOL_MODEL_RESPONSES,
    MAX_TOOL_RESULT_IMAGES,
    NESTED_CALL_ARGUMENTS_MAX_CHARS,
    NESTED_CALL_TEXT_MAX_CHARS,
    PROCESS_COMMAND_SUMMARY_MAX_CHARS,
    TOOL_PROGRESS_TAIL_MAX_BYTES,
    TOOL_PROGRESS_TAIL_MAX_LINES,
    EditLocation,
    ModelResponseUsage,
    NestedToolCall,
    ProcessEnded,
    ProjectConfigApplied,
    ToolApprovalRequested,
    ToolApprovalResolved,
    ToolApprovalReviewed,
    ToolCallRequested,
    ToolExecutionEnded,
    ToolExecutionProgress,
    ToolExecutionStarted,
    ToolNestedCallEnded,
    ToolNestedCallStarted,
    ToolResultReady,
    TrustRequested,
    TrustResolved,
    _ToolResultEvent,
)
from wisp.events.usage import (
    BillableTokenUsage,
    CompactionCompleted,
    CompactionPolicyStatus,
    CompactionStarted,
    ContextAccountingMethod,
    ContextBreakdown,
    ContextBudget,
    ContextEstimate,
    ContextEstimated,
    ContextItem,
    ContextObservation,
    ContextOverflow,
    ContextPressure,
    ContextSource,
    ContextSourceItem,
    ContextSourceUsage,
    ContextTurnGrowth,
    CostUnavailableReason,
    SessionBranchSummary,
    SessionCacheSummary,
    SessionCostSummary,
    SessionStats,
    SessionStatsReported,
    TokenUsage,
    UsageCost,
    UsageCostRates,
)

__all__ = [
    "BackgroundProcess",
    "MAX_EDIT_LINE",
    "MAX_EDIT_LOCATIONS",
    "MAX_NESTED_CALLS",
    "MAX_TOOL_MODEL_RESPONSES",
    "MAX_TOOL_RESULT_IMAGES",
    "NESTED_CALL_ARGUMENTS_MAX_CHARS",
    "NESTED_CALL_TEXT_MAX_CHARS",
    "NestedToolCall",
    "PROCESS_COMMAND_SUMMARY_MAX_CHARS",
    "TOOL_PROGRESS_TAIL_MAX_BYTES",
    "TOOL_PROGRESS_TAIL_MAX_LINES",
    "DEFAULT_AGENT_MODE",
    "MAX_RPC_CONNECTION_LABEL_CHARS",
    "MAX_RPC_CONNECTION_METHODS",
    "MAX_RPC_CONNECTION_PROVIDERS",
    "MAX_RPC_DEVICE_CODE_ATTEMPTS",
    "MAX_RPC_DEVICE_CODE_CHARS",
    "MAX_RPC_DEVICE_CODE_URI_CHARS",
    "MAX_RPC_MODEL_CATALOG_EFFORT_LEVELS",
    "MAX_RPC_MODEL_CATALOG_MODELS",
    "MAX_RPC_MODEL_CATALOG_MODELS_PER_PROVIDER",
    "MAX_RPC_MODEL_CATALOG_PROVIDERS",
    "MAX_RPC_MODEL_DISPLAY_CHARS",
    "MAX_GIT_DIFF_FILE_EDITS",
    "MAX_RPC_MODEL_EFFORT_CHARS",
    "MAX_RPC_MODEL_ID_CHARS",
    "MAX_RPC_OAUTH_EXPIRY_CHARS",
    "MAX_RPC_PROVIDER_ID_CHARS",
    "MAX_STARTUP_HISTORY_PREVIEW_LINES",
    "MAX_STARTUP_HISTORY_PREVIEW_LINE_CHARS",
    "AgentCompleted",
    "AgentMode",
    "AgentStarted",
    "BillableTokenUsage",
    "CodemodePresentation",
    "CodemodeSetting",
    "CodemodeState",
    "CodingSessionState",
    "CompactionCompleted",
    "CompactionPolicyStatus",
    "CompactionReason",
    "CompactionStarted",
    "ContextAccountingMethod",
    "ContextBreakdown",
    "ContextBudget",
    "ContextEstimate",
    "ContextEstimated",
    "ContextItem",
    "ContextObservation",
    "ContextOverflow",
    "ContextPressure",
    "ContextSource",
    "ContextSourceItem",
    "ContextSourceUsage",
    "ContextTurnGrowth",
    "CostUnavailableReason",
    "EditLocation",
    "ErrorEvent",
    "FinishReason",
    "ImageMediaType",
    "ImagePart",
    "JsonObject",
    "JsonObjectAdapter",
    "KnownWispEvent",
    "KnownWispEventAdapter",
    "EndedProcessState",
    "ManagedProcessState",
    "McpStatusUpdated",
    "MessageCompleted",
    "PluginsCatalogUpdated",
    "MessageDelta",
    "MessageRole",
    "MessageStarted",
    "ModelProviderAutoSwitched",
    "ModelResponseUsage",
    "PermissionMode",
    "PermissionState",
    "ProcessEnded",
    "ProjectConfigApplied",
    "ProjectFilesInvalidated",
    "ProviderRetrying",
    "QueueItemsRemoved",
    "QueueKind",
    "QueueMessageInjected",
    "QueueMode",
    "QueueUpdated",
    "RetryReason",
    "RpcCodemodeReported",
    "RpcCommandArgument",
    "RpcCommandDescriptor",
    "RpcCommandFinished",
    "RpcCommandStarted",
    "RpcCommandsReported",
    "RpcConnectionCatalogReported",
    "RpcConnectionCatalogSnapshot",
    "RpcConnectionMethodSnapshot",
    "RpcConnectionProviderSnapshot",
    "RpcDeviceCodeProgressReported",
    "RpcDeviceCodeReported",
    "RpcMcpHeaderFrom",
    "RpcMcpLoginStarted",
    "RpcMcpServerLaunch",
    "RpcMcpServerPreview",
    "RpcMcpServerSnapshot",
    "RpcMcpSnippetPreviewed",
    "RpcMcpStatusReported",
    "RpcMcpStatusSnapshot",
    "RpcMessageSnapshot",
    "RpcMessageToolCallSnapshot",
    "RpcMessageToolResultSnapshot",
    "RpcMessagesReported",
    "RpcModelCatalogEntry",
    "RpcModelCatalogReported",
    "RpcModelCatalogSnapshot",
    "RpcModelEffort",
    "RpcModelId",
    "RpcModelProviderSnapshot",
    "RpcModelSelectionSnapshot",
    "RpcPermissionsReported",
    "RpcGitDiffEdit",
    "RpcGitDiffFile",
    "RpcGitDiffReported",
    "RpcProjectFile",
    "RpcProjectFilesReported",
    "RpcProviderId",
    "RpcSessionCloned",
    "RpcSessionDeleted",
    "RpcSessionForked",
    "RpcSessionNameChanged",
    "RpcSessionSelected",
    "RpcSessionSummary",
    "RpcSessionTreeNavigated",
    "RpcSessionTreeNode",
    "RpcSessionTreeReported",
    "RpcSessionTreeUnreverted",
    "RpcSessionsReported",
    "RpcShellCompleted",
    "RpcShellProgress",
    "RpcSkillCatalogEntry",
    "RpcSkillCatalogSnapshot",
    "RpcSkillDiagnostic",
    "RpcSkillInvocationSnapshot",
    "RpcSkillsReported",
    "RpcProcessOutputChunk",
    "RpcInstalledPluginSummary",
    "RpcMarketplacePluginEntry",
    "RpcPendingProjectMarketplace",
    "RpcPendingProjectPlugin",
    "RpcPluginCommandEntry",
    "RpcPluginDiagnostic",
    "RpcPluginMarketplaceSummary",
    "RpcPluginMcpServerSummary",
    "RpcPluginsReported",
    "RpcPluginsSnapshot",
    "RpcProcessOutputReported",
    "RpcProcessSnapshot",
    "RpcProcessesReported",
    "RpcStartupHistoryPreview",
    "RpcStateReported",
    "RpcSubagentsReported",
    "RpcSettingsReloaded",
    "RpcEffectiveSettingsValues",
    "RpcOpenAICompatibleSettingsSnapshot",
    "RpcRetrySettingsSnapshot",
    "RpcSettingOverride",
    "RpcSettingOverrideSource",
    "RpcSettingsMcpServerSummary",
    "RpcSettingsReported",
    "RpcSettingsSnapshot",
    "RpcUserSettingsValues",
    "ReloadSettingName",
    "RpcTrustReported",
    "RpcUpdateInstalled",
    "RpcUpdateStatusReported",
    "RpcWorkspaceReported",
    "RpcStateSnapshot",
    "RunOutcome",
    "RunSetup",
    "SessionCacheSummary",
    "SessionCostSummary",
    "SessionDirectoryChanged",
    "SessionSaved",
    "SessionBranchSummary",
    "SessionStats",
    "SessionStatsReported",
    "SkillCatalogUpdated",
    "SkillInvoked",
    "SubagentKind",
    "SubagentKindName",
    "SubagentsState",
    "TokenUsage",
    "ToolApprovalRequested",
    "ToolApprovalResolved",
    "ToolApprovalReviewed",
    "ToolCallRequested",
    "ToolCallSnapshot",
    "ToolExecutionEnded",
    "ToolExecutionProgress",
    "ToolNestedCallEnded",
    "ToolNestedCallStarted",
    "ToolExecutionStarted",
    "ToolPresentationStatus",
    "ToolResultReady",
    "TrustRequested",
    "TrustResolved",
    "TrustState",
    "TuiImageProtocol",
    "TurnCompleted",
    "TurnStarted",
    "UpdateStatusSnapshot",
    "UsageCost",
    "UsageCostRates",
    "WarningEvent",
    "WebSearchPerformed",
    "WebSearchSource",
    "WispEvent",
    "_MessageOriginEvent",
    "_RpcSessionDerived",
    "_ToolResultEvent",
    "utc_now",
    "wisp_event_from_dict",
    "wisp_event_from_json",
]


KnownWispEvent = TypeAliasType(
    "KnownWispEvent",
    Annotated[
        AgentStarted
        | TurnStarted
        | ProviderRetrying
        | MessageStarted
        | MessageDelta
        | WebSearchPerformed
        | MessageCompleted
        | ContextEstimated
        | ContextPressure
        | ContextOverflow
        | ToolCallRequested
        | ToolExecutionStarted
        | ToolApprovalRequested
        | ToolApprovalResolved
        | TrustRequested
        | TrustResolved
        | ProjectConfigApplied
        | ToolExecutionProgress
        | ToolExecutionEnded
        | ToolResultReady
        | ProcessEnded
        | TurnCompleted
        | SessionSaved
        | SessionDirectoryChanged
        | CompactionStarted
        | CompactionCompleted
        | AgentCompleted
        | RpcCommandStarted
        | RpcCommandFinished
        | SessionStatsReported
        | RpcStateReported
        | RpcWorkspaceReported
        | RpcPermissionsReported
        | RpcCodemodeReported
        | RpcSubagentsReported
        | RpcSettingsReloaded
        | RpcProcessesReported
        | RpcProcessOutputReported
        | RpcCommandsReported
        | RpcModelCatalogReported
        | RpcConnectionCatalogReported
        | RpcDeviceCodeReported
        | RpcDeviceCodeProgressReported
        | RpcSkillsReported
        | RpcGitDiffReported
        | RpcProjectFilesReported
        | ProjectFilesInvalidated
        | RpcMcpStatusReported
        | RpcMcpSnippetPreviewed
        | RpcMcpLoginStarted
        | McpStatusUpdated
        | SkillCatalogUpdated
        | RpcMessagesReported
        | RpcSessionsReported
        | RpcSessionSelected
        | RpcSessionCloned
        | RpcSessionForked
        | RpcSessionNameChanged
        | RpcSessionTreeReported
        | RpcSessionTreeNavigated
        | RpcSessionTreeUnreverted
        | QueueUpdated
        | QueueItemsRemoved
        | QueueMessageInjected
        | SkillInvoked
        | ModelProviderAutoSwitched
        | ErrorEvent
        | ToolNestedCallStarted
        | ToolNestedCallEnded
        | WarningEvent
        | ToolApprovalReviewed
        | RpcShellProgress
        | RpcShellCompleted
        | RpcStartupHistoryPreview
        | RpcTrustReported
        | RpcSessionDeleted
        | RpcUpdateStatusReported
        | RpcUpdateInstalled
        | RpcSettingsReported
        | RpcPluginsReported
        | PluginsCatalogUpdated,
        Field(discriminator="type"),
    ],
)
KnownWispEventAdapter: TypeAdapter[KnownWispEvent] = TypeAdapter(KnownWispEvent)
JsonObjectAdapter: TypeAdapter[JsonObject] = TypeAdapter(JsonObject)


def wisp_event_from_json(line: str) -> KnownWispEvent:
    """Parse one JSONL event line into a typed Wisp event."""

    return KnownWispEventAdapter.validate_json(line)


def wisp_event_from_dict(data: JsonObject) -> KnownWispEvent:
    """Parse one event dictionary into a typed Wisp event."""

    return KnownWispEventAdapter.validate_python(data)
