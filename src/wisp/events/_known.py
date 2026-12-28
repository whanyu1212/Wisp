"""Complete event union and decoders, loaded only for typed envelope access."""

from __future__ import annotations

from typing import Annotated

from pydantic import Field, TypeAdapter
from typing_extensions import TypeAliasType

from wisp.events import errors, rpc, run, sessions, tools, usage
from wisp.events._base import JsonObject

KnownWispEvent = TypeAliasType(
    "KnownWispEvent",
    Annotated[
        run.AgentStarted
        | run.TurnStarted
        | run.ProviderRetrying
        | run.MessageStarted
        | run.MessageDelta
        | run.WebSearchPerformed
        | run.MessageCompleted
        | usage.ContextEstimated
        | usage.ContextPressure
        | usage.ContextOverflow
        | tools.ToolCallRequested
        | tools.ToolExecutionStarted
        | tools.ToolApprovalRequested
        | tools.ToolApprovalResolved
        | tools.TrustRequested
        | tools.TrustResolved
        | tools.ProjectConfigApplied
        | tools.ToolExecutionProgress
        | tools.ToolExecutionEnded
        | tools.ToolResultReady
        | tools.ProcessEnded
        | run.TurnCompleted
        | sessions.SessionSaved
        | sessions.SessionDirectoryChanged
        | usage.CompactionStarted
        | usage.CompactionCompleted
        | run.AgentCompleted
        | rpc.RpcCommandStarted
        | rpc.RpcCommandFinished
        | usage.SessionStatsReported
        | rpc.RpcStateReported
        | rpc.RpcWorkspaceReported
        | rpc.RpcPermissionsReported
        | rpc.RpcCodemodeReported
        | rpc.RpcSubagentsReported
        | rpc.RpcSettingsReloaded
        | rpc.RpcProcessesReported
        | rpc.RpcProcessOutputReported
        | rpc.RpcCommandsReported
        | rpc.RpcModelCatalogReported
        | rpc.RpcConnectionCatalogReported
        | rpc.RpcDeviceCodeReported
        | rpc.RpcDeviceCodeProgressReported
        | rpc.RpcSkillsReported
        | rpc.RpcGitDiffReported
        | rpc.RpcProjectFilesReported
        | rpc.ProjectFilesInvalidated
        | rpc.RpcMcpStatusReported
        | rpc.RpcMcpSnippetPreviewed
        | rpc.RpcMcpLoginStarted
        | rpc.McpStatusUpdated
        | rpc.SkillCatalogUpdated
        | sessions.RpcMessagesReported
        | sessions.RpcSessionsReported
        | sessions.RpcSessionSelected
        | sessions.RpcSessionCloned
        | sessions.RpcSessionForked
        | sessions.RpcSessionNameChanged
        | sessions.RpcSessionTitleGenerated
        | sessions.RpcSessionTreeReported
        | sessions.RpcSessionTreeNavigated
        | sessions.RpcSessionTreeUnreverted
        | sessions.QueueUpdated
        | sessions.QueueItemsRemoved
        | sessions.QueueMessageInjected
        | sessions.SkillInvoked
        | run.ModelProviderAutoSwitched
        | errors.ErrorEvent
        | tools.ToolNestedCallStarted
        | tools.ToolNestedCallEnded
        | errors.WarningEvent
        | tools.ToolApprovalReviewed
        | rpc.RpcShellProgress
        | rpc.RpcShellCompleted
        | rpc.RpcStartupHistoryPreview
        | rpc.RpcTrustReported
        | sessions.RpcSessionDeleted
        | rpc.RpcUpdateStatusReported
        | rpc.RpcUpdateInstalled
        | rpc.RpcSettingsReported
        | rpc.RpcPluginsReported
        | rpc.PluginsCatalogUpdated,
        Field(discriminator="type"),
    ],
)
KnownWispEventAdapter: TypeAdapter[KnownWispEvent] = TypeAdapter(KnownWispEvent)


def wisp_event_from_json(line: str) -> KnownWispEvent:
    """Parse one JSONL event line into a typed Wisp event."""

    return KnownWispEventAdapter.validate_json(line)


def wisp_event_from_dict(data: JsonObject) -> KnownWispEvent:
    """Parse one event dictionary into a typed Wisp event."""

    return KnownWispEventAdapter.validate_python(data)
