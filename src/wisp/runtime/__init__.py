"""Runtime extension substrate for Wisp."""

from __future__ import annotations

from importlib import import_module
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from wisp.tools.base import ToolExecutionMetadata, ToolPromptMetadata

    from .api import ExtensionAPI, WispRuntime
    from .commands import (
        CommandArgument,
        CommandCategory,
        CommandDescriptor,
        CommandRegistry,
        CommandRegistryError,
        DuplicateCommandError,
        UnknownCommandError,
    )
    from .event_bus import EventBus
    from .registry import ProviderRegistry, ToolRegistry, UnknownProviderError, UnknownToolError

_LAZY_EXPORTS = {
    "CommandArgument": "wisp.runtime.commands",
    "CommandCategory": "wisp.runtime.commands",
    "CommandDescriptor": "wisp.runtime.commands",
    "CommandRegistry": "wisp.runtime.commands",
    "CommandRegistryError": "wisp.runtime.commands",
    "DuplicateCommandError": "wisp.runtime.commands",
    "EventBus": "wisp.runtime.event_bus",
    "ExtensionAPI": "wisp.runtime.api",
    "ProviderRegistry": "wisp.runtime.registry",
    "ToolExecutionMetadata": "wisp.tools.base",
    "ToolPromptMetadata": "wisp.tools.base",
    "ToolRegistry": "wisp.runtime.registry",
    "UnknownCommandError": "wisp.runtime.commands",
    "UnknownProviderError": "wisp.runtime.registry",
    "UnknownToolError": "wisp.runtime.registry",
    "WispRuntime": "wisp.runtime.api",
}


def __getattr__(name: str) -> object:
    module_name = _LAZY_EXPORTS.get(name)
    if module_name is None:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    attribute = getattr(import_module(module_name), name)
    globals()[name] = attribute
    return attribute


def __dir__() -> list[str]:
    return sorted(__all__)


__all__ = [
    "CommandArgument",
    "CommandCategory",
    "CommandDescriptor",
    "CommandRegistry",
    "CommandRegistryError",
    "DuplicateCommandError",
    "EventBus",
    "ExtensionAPI",
    "ProviderRegistry",
    "ToolExecutionMetadata",
    "ToolRegistry",
    "ToolPromptMetadata",
    "UnknownCommandError",
    "UnknownProviderError",
    "UnknownToolError",
    "WispRuntime",
]
