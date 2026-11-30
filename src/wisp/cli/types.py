"""Shared CLI types for Wisp."""

from __future__ import annotations

from enum import StrEnum
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from wisp.providers.base import ProviderError

    class _RenderedPrintError(ProviderError):
        """Raised after print mode has already rendered the terminal failure."""


class OutputMode(StrEnum):
    """CLI output/application modes."""

    text = "text"
    json = "json"
    rpc = "rpc"
    tui = "tui"


def __getattr__(name: str) -> object:
    if name == "_RenderedPrintError":
        from wisp.providers.base import ProviderError

        class _RenderedPrintError(ProviderError):
            """Raised after print mode has already rendered the terminal failure."""

        globals()[name] = _RenderedPrintError
        return _RenderedPrintError
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
