"""Provider implementations."""

from importlib import import_module
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    # Import-time cost is what this module defers, and TYPE_CHECKING blocks never
    # run. Declaring the lazy exports here keeps `from wisp.providers import
    # OpenAIProvider` a concrete type for the typed embedders this package
    # advertises via py.typed, which a bare `__getattr__` would erase to `object`.
    from wisp.retry import RetryPolicy, RetrySettings

    from .anthropic import AnthropicProvider
    from .base import ContextOverflowError, ToolCallResult, ToolSpec
    from .deepseek import DeepSeekProvider
    from .events import (
        ProviderEvent,
        ProviderFailureKind,
        ProviderFinishReason,
        ProviderResponseCompleted,
        ProviderResponseFailed,
        ProviderResponseStarted,
        ProviderRetrying,
        ProviderTextDelta,
        ProviderThinkingDelta,
        ProviderToolCallCompleted,
        ProviderWebSearch,
        ProviderWebSource,
        ToolCall,
    )
    from .fake import FakeProvider, ProviderRequest, ScriptedProvider
    from .google import GoogleProvider
    from .openai import OpenAIProvider
    from .openai_codex import OpenAICodexProvider
    from .openai_compatible import OpenAICompatibleProvider
    from .xai import XAIProvider

# Provider classes and shared provider types are resolved on attribute access rather
# than at package import so importing a lightweight submodule (such as `wisp.providers.names`)
# does not pull in `wisp.retry`, `wisp.events`, `wisp.tools`, or `wisp.config`.
_LAZY_EXPORTS = {
    "AnthropicProvider": ".anthropic",
    "ContextOverflowError": ".base",
    "DeepSeekProvider": ".deepseek",
    "FakeProvider": ".fake",
    "GoogleProvider": ".google",
    "OpenAICodexProvider": ".openai_codex",
    "OpenAICompatibleProvider": ".openai_compatible",
    "OpenAIProvider": ".openai",
    "ProviderEvent": ".events",
    "ProviderFailureKind": ".events",
    "ProviderFinishReason": ".events",
    "ProviderRequest": ".fake",
    "ProviderResponseCompleted": ".events",
    "ProviderResponseFailed": ".events",
    "ProviderResponseStarted": ".events",
    "ProviderRetrying": ".events",
    "ProviderTextDelta": ".events",
    "ProviderThinkingDelta": ".events",
    "ProviderToolCallCompleted": ".events",
    "ProviderWebSearch": ".events",
    "ProviderWebSource": ".events",
    "RetryPolicy": "wisp.retry",
    "RetrySettings": "wisp.retry",
    "ScriptedProvider": ".fake",
    "ToolCall": ".events",
    "ToolCallResult": ".base",
    "ToolSpec": ".base",
    "XAIProvider": ".xai",
}


def __getattr__(name: str) -> object:
    module_name = _LAZY_EXPORTS.get(name)
    if module_name is None:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    module = (
        import_module(module_name, __name__)
        if module_name.startswith(".")
        else import_module(module_name)
    )
    attribute = getattr(module, name)
    globals()[name] = attribute
    return attribute


def __dir__() -> list[str]:
    return sorted(__all__)


__all__ = [
    "AnthropicProvider",
    "ContextOverflowError",
    "DeepSeekProvider",
    "FakeProvider",
    "GoogleProvider",
    "OpenAICodexProvider",
    "OpenAIProvider",
    "OpenAICompatibleProvider",
    "XAIProvider",
    "ProviderEvent",
    "ProviderFailureKind",
    "ProviderFinishReason",
    "ProviderRequest",
    "ProviderResponseCompleted",
    "ProviderResponseFailed",
    "ProviderResponseStarted",
    "ProviderRetrying",
    "ProviderTextDelta",
    "ProviderThinkingDelta",
    "ProviderToolCallCompleted",
    "ProviderWebSearch",
    "ProviderWebSource",
    "ScriptedProvider",
    "RetryPolicy",
    "RetrySettings",
    "ToolCall",
    "ToolCallResult",
    "ToolSpec",
]
