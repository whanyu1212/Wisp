"""Lightweight built-in provider name registry for startup preflight without SDK imports."""

from __future__ import annotations

BUILTIN_PROVIDER_NAMES: frozenset[str] = frozenset(
    {
        "fake",
        "openai",
        "xai",
        "deepseek",
        "openai-codex",
        "anthropic",
        "google",
    }
)

__all__ = ["BUILTIN_PROVIDER_NAMES"]
