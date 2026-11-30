"""Typed command models for Wisp JSONL RPC."""

from __future__ import annotations

from importlib import import_module
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from wisp.rpc.commands import (
        AddMcpServerCommand,
        ApprovalCommand,
        ApprovalScope,
        BeginDeviceCodeCommand,
        CancelCommand,
        ClearQueueCommand,
        CloneSessionCommand,
        CompactCommand,
        ConfigureCommand,
        DisconnectProviderCommand,
        FollowUpCommand,
        ForkSessionCommand,
        GetCodemodeCommand,
        GetCommandsCommand,
        GetConnectionCatalogCommand,
        GetGitDiffCommand,
        GetMcpStatusCommand,
        GetMessagesCommand,
        GetModelCatalogCommand,
        GetPermissionsCommand,
        GetProjectFilesCommand,
        GetQueueStateCommand,
        GetSessionsCommand,
        GetSessionStatsCommand,
        GetSessionTreeCommand,
        GetSkillsCommand,
        GetStateCommand,
        GetSubagentsCommand,
        InitCommand,
        LoginMcpServerCommand,
        LogoutMcpServerCommand,
        MarkMcpToolsReadOnlyCommand,
        NavigateSessionTreeCommand,
        NewSessionCommand,
        PopQueueCommand,
        PreviewMcpSnippetCommand,
        PromptCommand,
        ReconnectMcpCommand,
        ReloadCommand,
        RemoveMcpServerCommand,
        RevokeCommandRuleCommand,
        RpcCommand,
        SelectSessionCommand,
        SetCodemodeCommand,
        SetMcpServerEnabledCommand,
        SetPermissionsCommand,
        SetQueueModeCommand,
        SetSessionNameCommand,
        SetSubagentsCommand,
        ShutdownCommand,
        SteerCommand,
        StoreApiKeyCommand,
        TrustCommand,
        UnrevertSessionTreeCommand,
    )

__all__ = [
    "GetPermissionsCommand",
    "SetPermissionsCommand",
    "RevokeCommandRuleCommand",
    "GetCodemodeCommand",
    "SetCodemodeCommand",
    "GetSubagentsCommand",
    "SetSubagentsCommand",
    "ApprovalCommand",
    "ApprovalScope",
    "BeginDeviceCodeCommand",
    "CancelCommand",
    "ClearQueueCommand",
    "CloneSessionCommand",
    "CompactCommand",
    "ConfigureCommand",
    "DisconnectProviderCommand",
    "FollowUpCommand",
    "ForkSessionCommand",
    "GetCommandsCommand",
    "GetConnectionCatalogCommand",
    "GetModelCatalogCommand",
    "GetProjectFilesCommand",
    "GetGitDiffCommand",
    "GetMcpStatusCommand",
    "SetMcpServerEnabledCommand",
    "MarkMcpToolsReadOnlyCommand",
    "RemoveMcpServerCommand",
    "ReconnectMcpCommand",
    "ReloadCommand",
    "LoginMcpServerCommand",
    "LogoutMcpServerCommand",
    "AddMcpServerCommand",
    "GetMessagesCommand",
    "GetQueueStateCommand",
    "GetSessionTreeCommand",
    "GetSessionStatsCommand",
    "GetSessionsCommand",
    "GetSkillsCommand",
    "GetStateCommand",
    "InitCommand",
    "NavigateSessionTreeCommand",
    "NewSessionCommand",
    "PopQueueCommand",
    "PreviewMcpSnippetCommand",
    "PromptCommand",
    "RpcCommand",
    "SelectSessionCommand",
    "SetSessionNameCommand",
    "SetQueueModeCommand",
    "ShutdownCommand",
    "SteerCommand",
    "StoreApiKeyCommand",
    "TrustCommand",
    "UnrevertSessionTreeCommand",
]

_EXPORT_SET = frozenset(__all__)


def __getattr__(name: str) -> object:
    if name not in _EXPORT_SET:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    attribute = getattr(import_module("wisp.rpc.commands"), name)
    globals()[name] = attribute
    return attribute


def __dir__() -> list[str]:
    return sorted(__all__)
