"""Application-facing coding-session coordination."""

from __future__ import annotations

from importlib import import_module
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from wisp.coding.compaction import (
        AlreadyCompactedError,
        CompactionSummaryError,
        ManualCompactionPlan,
        NothingToCompactError,
    )
    from wisp.coding.configuration import (
        CodingSessionConfiguration,
        resolve_coding_session_configuration,
    )
    from wisp.coding.session import CodingSession
    from wisp.events import CodingSessionState

_LAZY_EXPORTS = {
    "AlreadyCompactedError": "wisp.coding.compaction",
    "CodingSession": "wisp.coding.session",
    "CodingSessionConfiguration": "wisp.coding.configuration",
    "CodingSessionState": "wisp.events",
    "CompactionSummaryError": "wisp.coding.compaction",
    "ManualCompactionPlan": "wisp.coding.compaction",
    "NothingToCompactError": "wisp.coding.compaction",
    "resolve_coding_session_configuration": "wisp.coding.configuration",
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
    "AlreadyCompactedError",
    "CodingSession",
    "CodingSessionConfiguration",
    "CodingSessionState",
    "CompactionSummaryError",
    "ManualCompactionPlan",
    "NothingToCompactError",
    "resolve_coding_session_configuration",
]
