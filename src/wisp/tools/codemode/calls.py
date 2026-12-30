"""What a codemode script's tool calls exchange with the executor that runs them."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass

from typing_extensions import TypeAliasType

from wisp.tool_types import ToolFailureCode

CODEMODE = "codemode"


@dataclass(frozen=True, slots=True)
class NestedCallResult:
    """The outcome of one tool call a script made.

    Attributes:
        text (str): What the tool returned, or why the call failed.
        is_error (bool): Whether the call failed.
        incomplete (bool): Whether the text is only part of the tool's result: cut
            at the size limit, or stopped early by the tool, as `grep` does at
            ``max_results``.
        value (object): The tool's structured result, copied through JSON, or None
            when it returned none. Only a script's calls carry it.
        value_error (str | None): Why the structured result the tool returned
            cannot be given to the script, such as its size.
        denial_feedback (bool): Keep this denial in the model's preview even
            if the script catches the error.
        failure_code (ToolFailureCode | None): Executor classification, when available.
        retryable (bool): Executor guidance, never permission to replay a call.
        recovery_hint (str | None): Bounded suggestion for correcting the request.
        exit_code (int | None): Shell status when reported, independent of tool failure.
    """

    text: str
    is_error: bool = False
    incomplete: bool = False
    value: object = None
    value_error: str | None = None
    denial_feedback: bool = False
    failure_code: ToolFailureCode | None = None
    retryable: bool = False
    recovery_hint: str | None = None
    exit_code: int | None = None


@dataclass(frozen=True, slots=True)
class ResultLimits:
    """The most of one tool's result a nested call returns.

    Attributes:
        max_bytes (int): UTF-8 bytes of text.
        max_lines (int): Lines of text.
    """

    max_bytes: int
    max_lines: int


# A script filters tool output before it reaches the model, so its calls may
# return more than a direct call does. Keep each result below the script's
# 1 MiB print limit so printing it cannot end the script. Two hundred results
# of this size also fit its 128 MiB heap.
SCRIPT_RESULT_LIMITS = ResultLimits(max_bytes=512 * 1024, max_lines=50_000)


# Runs a call a script made, by tool name and keyword arguments, under the run's
# tool policy. The executor provides it; see `ConfiguredToolExecutor.run_nested`.
NestedToolCaller = TypeAliasType(
    "NestedToolCaller", Callable[[str, Mapping[str, object]], Awaitable[NestedCallResult]]
)
