"""The codemode tool: the model writes a Python script that calls other tools.

A script can fan out many calls with `asyncio.gather`, chain calls on earlier
answers, and filter what it reads. The model sees the script's output and any
denial feedback. Each call is subject to the run's tool policy (see
`ConfiguredToolExecutor.run_codemode`), so the script itself needs no approval and
grants none. Scripts may call permitted read, mutation and command tools.
"""

from __future__ import annotations

import keyword
import logging
from collections import Counter
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Protocol

from wisp.tool_types import ToolSafety
from wisp.tools.base import Tool, ToolArguments, ToolInputSchema, ToolPromptMetadata
from wisp.tools.codemode.calls import (
    CODEMODE,
    SCRIPT_RESULT_LIMITS,
    NestedCallResult,
    NestedToolCaller,
)
from wisp.tools.codemode.guidance import SCRIPT_GUIDE
from wisp.tools.codemode.output import save_output, with_footer
from wisp.tools.codemode.result_types import (
    STUB_IMPORTS,
    ResultType,
    _split_top_level_union,
    result_type,
)
from wisp.tools.codemode.sandbox import ScriptFunction, ScriptLimits, ScriptRun, run_script
from wisp.tools.codemode.state import ScriptState
from wisp.tools.context import ToolContext
from wisp.tools.output_store import OutputStore, SavedOutput, SaveStatus, saved_output_notice
from wisp.tools.result import ToolError, ToolResult

_JSON_TYPES = {
    "string": "str",
    "integer": "int",
    "number": "float",
    "boolean": "bool",
    "null": "None",
    "array": "list[Any]",
}

_HELPER_NAMES = frozenset(
    {"store", "try_store", "load", "delete", "gather_settled", "_asyncio", "_TOOL_NAMES"}
)
# A loaded key has no statically known shape. Any lets scripts use ordinary dict
# and list operations; the host validates strict JSON when a value is stored.
_STATE_STUBS = """\
async def store(key: str, value: object) -> None: ...
async def try_store(key: str, value: object) -> bool: ...
async def load(key: str) -> Any: ...
async def delete(key: str) -> bool: ...
"""

# A failed script's message stays under the executor's cap on the errors a model is
# shown (2,000 characters), so that cap never cuts off the list of calls it made.
_FAILURE_MESSAGE_CHARS = 1_900
# Room for the "[N more characters]" markers that shortened parts carry.
_SHORTENED_MARKER_CHARS = 64
# The most a failure's list of calls may take, so the error always keeps room.
_FAILURE_CALLS_CHARS = 600

# Run in the sandbox before every script. `asyncio.gather` ends on the first failed
# call and drops the results of the rest, and the sandbox's `gather` takes no
# `return_exceptions`, so each call is wrapped to hand its error back as a value.
#
# Only a failed tool call is handed back, which `CodemodeTool._function` raises as
# a plain RuntimeError reading "<tool> failed: ...". The sandbox also raises
# RuntimeError, or a subclass, for bugs in the script itself (endless recursion,
# a dict changed while iterating, a coroutine awaited twice), and those must still
# end it. The alias keeps `asyncio` itself for the script to import.
_HELPERS = """\
import asyncio as _asyncio


async def gather_settled(*calls):
    async def settled(call):
        try:
            return await call
        except RuntimeError as error:
            tool, failed, _ = str(error).partition(" failed: ")
            if type(error).__name__ != "RuntimeError" or not failed or tool not in _TOOL_NAMES:
                raise
            return error

    return await _asyncio.gather(*[settled(call) for call in calls])
"""


def _helpers(tool_names: tuple[str, ...]) -> str:
    """Return the helper code for a run whose scripts may call ``tool_names``.

    A failed call reaches the script as a plain `RuntimeError` reading
    `<tool> failed: …`: monty keeps only the message of an error the host raises,
    so no mark on it survives. `gather_settled` therefore hands back only errors
    that name one of the run's own tools. A script that raises that message
    itself is handed back too, which is the remaining, harmless gap.
    """

    # `repr` quotes each name, so no name can change the helper's code.
    return f"_TOOL_NAMES = {tool_names!r}\n{_HELPERS}"


# The last line of a result that is only part of the tool's answer, so a script
# can check for it before counting or searching the rest.
INCOMPLETE_MARKER = "[result incomplete]"

_logger = logging.getLogger(__name__)

CODEMODE_PROMPT = ToolPromptMetadata(
    prompt_snippet="codemode: run a Python script that calls the permitted tools.",
    guidelines=(
        "Use direct tools for simple lookups when offered. Use codemode to filter large "
        "results locally and group independent lookups. Reuse known schemas and results. "
        "Once the fields are known, finish dependent reads in one script. Return the answer "
        "or the specific missing fields instead of previewing each step.",
    ),
)


class ScriptableTool(Protocol):
    """What a script needs to know about a tool it may call."""

    @property
    def name(self) -> str: ...

    @property
    def description(self) -> str: ...

    @property
    def input_schema(self) -> ToolInputSchema: ...


@dataclass(frozen=True, slots=True)
class _Signature:
    """One callable tool as a script sees it."""

    name: str
    parameters: str
    # How its structured result is typed, or None when it returns text.
    result: ResultType | None = None

    def declarations(self, prefix: str) -> tuple[str, str]:
        """Type-check both call styles against identical keyword parameters."""
        annotation = self.result.annotation if self.result is not None else "str"
        return (
            f"async def {self.name}({self.parameters}) -> {annotation}: ...",
            f"async def {prefix}{self.name}({self.parameters}) -> dict[str, Any]: ...",
        )


def _result_prefix(names: frozenset[str]) -> str:
    """Choose a prefix that cannot shadow an existing callable."""
    occupied = {name.partition("__")[0] for name in names}
    prefix = "result"
    index = 2
    while prefix in occupied:
        prefix = f"result{index}"
        index += 1
    return prefix + "__"


@dataclass(slots=True)
class _CallLog:
    """The calls one script made, for its result."""

    by_tool: Counter[str] = field(default_factory=Counter)
    failed: int = 0
    incomplete: int = 0
    denials: list[str] = field(default_factory=list)

    def with_feedback(self, text: str, visible: str) -> str:
        """Include caught denials before fitting the preview and its recovery footer.

        Args:
            text (str): Script output or failure message.
            visible (str): The portion the model would see without a feedback prefix.

        Returns:
            str: The text with any missing denial reasons prepended.
        """
        # Adding one reason can push another out of view. Keep them together.
        if all(reason in visible for reason in self.denials):
            return text
        return "\n".join([*self.denials, text])

    def preview(
        self, body: str, context: ToolContext, status: SaveStatus | None = None
    ) -> tuple[str, bool]:
        """Fit feedback and script output around the reserved recovery footer.

        Args:
            body (str): Original script output, also used for saved output.
            context (ToolContext): Byte and line limits for the preview.
            status (SaveStatus | None): Recovery information for shortened output.

        Returns:
            tuple[str, bool]: Model-visible text and whether it was shortened.
        """
        footer = f"[{self.line()}]"
        text, truncated = with_footer(body, footer, context, status)
        preview = self.with_feedback(body, text)
        if preview == body:
            return text, truncated
        return with_footer(preview, footer, context, status)

    @property
    def total(self) -> int:
        return sum(self.by_tool.values())

    def line(self, max_chars: int | None = None) -> str:
        """Summarize the calls, naming tools until ``max_chars`` and counting the rest."""

        if not self.by_tool:
            return "No tool calls."
        noun = "call" if self.total == 1 else "calls"
        notes = [
            f"{count} {label}"
            for count, label in ((self.failed, "failed"), (self.incomplete, "incomplete"))
            if count
        ]
        counted = f" ({', '.join(notes)})" if notes else ""
        head = f"{self.total} tool {noun}{counted}: "
        entries = [
            name if count == 1 else f"{name} ×{count}" for name, count in self.by_tool.items()
        ]
        line = head + ", ".join(entries)
        if max_chars is None or len(line) <= max_chars:
            return line
        # Leave room for the ", and N more tools" that ends a shortened list.
        budget = max_chars - len(head) - len(f", and {len(entries)} more tools")
        named: list[str] = []
        for entry in entries:
            if len(", ".join([*named, entry])) > budget:
                break
            named.append(entry)
        rest = f"{len(entries) - len(named)} more tools"
        return head + (f"{', '.join(named)}, and {rest}" if named else rest)


class CodemodeTool:
    """Run a Python script whose only way out is calling the run's permitted tools."""

    name = CODEMODE
    # The script itself touches nothing; every call it makes is checked on its own.
    safety: ToolSafety = "read"
    input_schema: ToolInputSchema = {
        "type": "object",
        "properties": {
            "code": {
                "type": "string",
                "description": "The Python script. Its last expression is its result.",
            },
            "title": {
                "type": "string",
                "description": "What the script does, in a few words, such as "
                "'count TODOs per crate'. Shown to the user.",
            },
        },
        "required": ["code"],
        "additionalProperties": False,
    }

    def __init__(
        self,
        tools: Sequence[ScriptableTool],
        call: NestedToolCaller,
        *,
        discoverable: Sequence[ScriptableTool] = (),
        limits: ScriptLimits | None = None,
        state: ScriptState | None = None,
        output_store: OutputStore | None = None,
        discovery_tools: Sequence[Tool] = (),
        mcp_proxy: bool = False,
        proxy_targets: tuple[str, ...] = (),
    ) -> None:
        """Offer ``tools`` to scripts, running each call a script makes with ``call``.

        Args:
            tools (Sequence[ScriptableTool]): The tools a script may call, named in
                the description. A tool whose name or parameters are not Python
                identifiers is left out, here and in ``discoverable``.
            call (NestedToolCaller): Runs one call under the run's tool policy.
            discoverable (Sequence[ScriptableTool]): Further tools a script may call
                by name without the description listing them: the MCP tools a run
                finds on demand, which `mcp_search` describes. Leaving them out
                keeps the description short and the same from run to run.
            limits (ScriptLimits | None): The bounds scripts run under; None uses
                the defaults.
            state (ScriptState | None): Shared transactional JSON state. None uses
                fresh ephemeral state retained by this tool instance.
            output_store (OutputStore | None): Shared store exposed by read_output.
                None leaves truncated output unrecoverable.
            discovery_tools (Sequence[Tool]): Per-run catalog readers, offered beside
                codemode and callable from scripts without granting target permissions.
            mcp_proxy (bool): Whether the run provides the MCP proxy. A custom
                tool with the same name uses its own calling convention.
            proxy_targets (tuple[str, ...]): Complete script-only fallback names.
                Empty for on-demand discovery or when no fallback is needed.
        """

        self.discovery_tools = tuple(discovery_tools)
        tools = (*tools, *self.discovery_tools)
        taken = _HELPER_NAMES | frozenset(tool.name for tool in (*tools, *discoverable))
        self._prefix = _result_prefix(taken)
        taken = taken | frozenset(self._prefix + name for name in taken)
        mapping_type = _stub_alias("Mapping", taken)
        taken = taken | {mapping_type}
        listed = tuple(
            signature
            for tool in tools
            if (signature := _signature(tool, taken, mapping_type=mapping_type)) is not None
        )
        found = tuple(
            signature
            for tool in discoverable
            if (signature := _signature(tool, taken, mapping_type=mapping_type)) is not None
        )
        self._signatures = (*listed, *found)
        self._results = {
            signature.name: signature.result
            for signature in self._signatures
            if signature.result is not None
        }
        self._call = call
        self._limits = limits or ScriptLimits()
        self._state = state if state is not None else ScriptState()
        self._output_store = output_store
        self.description = _description(
            listed,
            self._limits,
            result_prefix=self._prefix,
            discoverable=bool(found),
            unified_discovery=bool(discovery_tools),
            mcp_proxy=mcp_proxy,
            proxy_targets=proxy_targets,
        )
        declarations = [
            declaration
            for signature in self._signatures
            if signature.result is not None
            for declaration in signature.result.declarations
        ]
        for signature in self._signatures:
            declarations.extend(signature.declarations(self._prefix))
        mapping_import = (
            "from collections.abc import Mapping\n"
            if mapping_type == "Mapping"
            else f"from collections.abc import Mapping as {mapping_type}\n"
        )
        self._stubs = mapping_import + STUB_IMPORTS + _STATE_STUBS + "\n".join(declarations) + "\n"

    @property
    def tool_names(self) -> tuple[str, ...]:
        """The tools a script may call."""

        return tuple(signature.name for signature in self._signatures)

    async def run(self, arguments: ToolArguments, context: ToolContext) -> ToolResult:
        code = arguments.get("code")
        if not isinstance(code, str) or not code.strip():
            raise ToolError(
                "codemode needs a non-empty `code` string.",
                failure_code="invalid_arguments",
                retryable=True,
            )
        log = _CallLog()
        transaction = self._state.transaction()
        try:
            run = await run_script(
                code,
                functions={
                    **{name: self._function(name, log) for name in self.tool_names},
                    **{
                        self._prefix + name: self._function(name, log, envelope=True)
                        for name in self.tool_names
                    },
                    "store": transaction.store,
                    "try_store": transaction.try_store,
                    "load": transaction.load,
                    "delete": transaction.delete,
                },
                stubs=self._stubs,
                limits=self._limits,
                helpers=_helpers(self.tool_names),
            )
            if run.failure == "internal":
                # Wisp's own helpers did not load, so the script never ran: not a
                # mistake the model can fix by rewriting it.
                _logger.error("codemode's helpers did not load: %s", run.error)
                raise ToolError(
                    "codemode could not start: its own setup failed, so no script can run. "
                    "Call the tools directly.",
                    failure_code="internal_error",
                )
            if run.failure is not None:
                # External effects already performed stand; only script state rolls back.
                status = await save_output(run.printed, self._output_store) if run.printed else None
                notice = saved_output_notice([("script", status)])
                raise ToolError(_failure_message(run, log, notice))
            body = "\n".join(part for part in (run.printed.rstrip("\n"), run.value) if part)
            text, truncated = log.preview(body, context)
            data: dict[str, object] = {"calls": log.total, "failed_calls": log.failed}
            if truncated and body:
                status = await save_output(body, self._output_store)
                text, _ = log.preview(body, context, status)
                if isinstance(status, SavedOutput):
                    data["output_id"] = status.output_id
            result = ToolResult(
                text=text,
                data=data,
                truncated=truncated,
            )
            transaction.commit()
            return result
        finally:
            transaction.close()

    def _function(self, name: str, log: _CallLog, *, envelope: bool = False) -> ScriptFunction:
        call = self._call
        returns = self._results.get(name)

        async def call_tool(*args: object, **kwargs: object) -> object:
            if args:
                raise TypeError(f"Call {name} with keyword arguments, such as {name}(path=...).")
            log.by_tool[name] += 1
            result = await call(name, kwargs)
            value, problem = _call_value(result, returns, log)
            if problem is not None:
                log.failed += 1
                if result.denial_feedback:
                    log.denials.append(result.text)
            if envelope:
                return {
                    "ok": problem is None,
                    "value": value,
                    "error": problem,
                    "failure_code": result.failure_code
                    if result.is_error
                    else ("invalid_result" if problem is not None else None),
                    "retryable": result.retryable,
                    "recovery_hint": result.recovery_hint,
                    "incomplete": result.incomplete and returns is None,
                    "exit_code": result.exit_code,
                }
            if problem is not None:
                raise RuntimeError(f"{name} failed: {problem}")
            return value

        return call_tool


def _failure_message(run: ScriptRun, log: _CallLog, notice: str | None = None) -> str:
    """Describe a failed script: its error, what it printed, and the calls it made.

    The list of calls is kept whole and the rest shares what room is left: the error
    keeps its start, where the cause is named, and the printout its end, closest to
    where the script failed. Without a printout the error has all the room, so a type
    check reporting several mistakes shows more than one.
    """

    heading = f"Script failed ({run.failure}): "
    printed_label = "Printed before it failed:\n"
    calls = f"Calls made before it failed: {log.line(_FAILURE_CALLS_CHARS)}"
    effects = "External effects are not rolled back. Inspect completed calls before retrying."
    recovery = ([notice] if notice else []) + ([effects] if log.total else [])
    room = (
        _FAILURE_MESSAGE_CHARS
        - len(heading)
        - len(calls)
        - sum(len(item) + 1 for item in recovery)
        - _SHORTENED_MARKER_CHARS
        - 4
    )
    error_room = room * 2 // 5 if run.printed else room
    error = run.error or ""
    error = log.with_feedback(error, error[:error_room])
    if not run.printed:
        return "\n".join([heading + _head(error, room), *recovery, calls])
    printed_room = room - error_room - len(printed_label)
    return "\n".join(
        [
            heading + _head(error, error_room),
            printed_label + _tail(run.printed, printed_room),
            *recovery,
            calls,
        ]
    )


def _head(text: str, limit: int) -> str:
    """The first ``limit`` characters of ``text``, marked when shortened."""

    limit = max(0, limit)
    if len(text) <= limit:
        return text
    return f"{text[:limit]}… [{len(text) - limit} more characters]"


def _tail(text: str, limit: int) -> str:
    """The last ``limit`` characters of ``text``, marked when shortened."""

    limit = max(0, limit)
    if len(text) <= limit:
        return text
    tail = text[-limit:] if limit else ""
    return f"[{len(text) - limit} earlier characters] …{tail}"


def callable_by_name(tool: ScriptableTool) -> bool:
    """Report whether a script can call ``tool`` as a function of its own name.

    Returns:
        bool: False when the tool's name or one of its parameters is not a Python
        identifier. Scripts reach such MCP tools through `mcp_call`.
    """

    return _signature(tool, frozenset()) is not None


def _stub_alias(name: str, taken: frozenset[str]) -> str:
    """Return ``name`` or a leading-underscore alias absent from ``taken``."""

    alias = name
    while alias in taken:
        alias = f"_{alias}"
    return alias


def _signature(
    tool: ScriptableTool, taken: frozenset[str], *, mapping_type: str = "Mapping"
) -> _Signature | None:
    """Declare ``tool`` as a keyword-only async Python function, or None if it can't be.

    A tool with an output schema returns its structured result, typed from that
    schema (see `result_types`); any other returns its text. ``taken`` holds the
    names a result type's declarations must not reuse.
    """

    if not _is_identifier(tool.name) or tool.name in _HELPER_NAMES:
        return None
    properties = tool.input_schema.get("properties")
    required = tool.input_schema.get("required")
    properties = properties if isinstance(properties, Mapping) else {}
    # MCP servers send schemas of any draft; older ones nest lists in `required`.
    required_names = (
        {name for name in required if isinstance(name, str)}
        if isinstance(required, list)
        else set()
    )
    parameters: list[str] = []
    # Required parameters first, so the declaration is valid Python.
    for name in sorted(properties, key=lambda name: name not in required_names):
        parameter = _parameter(
            name, properties[name], required=name in required_names, mapping_type=mapping_type
        )
        if parameter is None:
            return None
        parameters.append(parameter)
    if _accepts_extra_arguments(tool.input_schema):
        extra_name = "kwargs"
        while extra_name in properties:
            extra_name = f"_{extra_name}"
        parameters.append(f"**{extra_name}: Any")
    has_named = any(not parameter.startswith("**") for parameter in parameters)
    listed = f"*, {', '.join(parameters)}" if has_named else ", ".join(parameters)
    output_schema = getattr(tool, "output_schema", None)
    returns = result_type(
        tool.name, output_schema if isinstance(output_schema, Mapping) else None, taken=taken
    )
    return _Signature(
        name=tool.name,
        parameters=listed,
        result=returns,
    )


def _call_value(
    result: NestedCallResult, returns: ResultType | None, log: _CallLog
) -> tuple[object, str | None]:
    """Convert a child outcome once for both exceptions and result dictionaries."""
    if result.is_error:
        return None, result.text
    if returns is not None:
        return _structured(result, returns)
    if not result.incomplete:
        return result.text, None
    log.incomplete += 1
    separator = "" if not result.text or result.text.endswith("\n") else "\n"
    return f"{result.text}{separator}{INCOMPLETE_MARKER}", None


def _structured(result: NestedCallResult, returns: ResultType) -> tuple[object, str | None]:
    """The value a structured tool's call gives its script, or why it has none.

    The stub promises the script a value, so a call without one fails rather than
    falling back to text.
    """

    if result.value_error is not None:
        return None, result.value_error
    value = result.value
    if not isinstance(value, dict):
        return None, "it returned no structured result"
    if returns.kind == "unwrapped":
        if "result" not in value:
            return None, "its structured result has no `result` field"
        return value["result"], None
    return value, None


def _accepts_extra_arguments(schema: ToolInputSchema) -> bool:
    """Report whether an input schema explicitly admits undeclared keyword arguments."""

    patterns = schema.get("patternProperties")
    extra = schema.get("additionalProperties")
    return (
        (isinstance(patterns, Mapping) and bool(patterns))
        or extra is True
        or isinstance(extra, Mapping)
    )


def _json_type_annotation(name: object, *, mapping_type: str) -> str:
    if name == "object":
        return f"{mapping_type}[str, Any]"
    return _JSON_TYPES.get(name, "object") if isinstance(name, str) else "object"


_PARAM_ANYOF_METADATA_KEYS = frozenset(
    {
        "anyOf",
        "description",
        "title",
        "default",
        "examples",
        "$comment",
        "deprecated",
        "readOnly",
        "writeOnly",
    }
)


def _parameter_type(schema: object, *, mapping_type: str = "Mapping", depth: int = 0) -> str:
    """Map one JSON Schema property to a Python stub annotation."""

    if not isinstance(schema, Mapping) or depth > 4:
        return "object"
    if "anyOf" in schema and _PARAM_ANYOF_METADATA_KEYS.issuperset(schema):
        variants = schema["anyOf"]
        if not isinstance(variants, list) or not 1 <= len(variants) <= 8:
            return "object"
        parts: list[str] = []
        for variant in variants:
            member = _parameter_type(variant, mapping_type=mapping_type, depth=depth + 1)
            if member == "object":
                return "object"
            parts.extend(_split_top_level_union(member))
        return " | ".join(dict.fromkeys(parts))
    json_type = schema.get("type")
    if isinstance(json_type, str):
        kind = _json_type_annotation(json_type, mapping_type=mapping_type)
    elif isinstance(json_type, list) and json_type:
        members = [_json_type_annotation(member, mapping_type=mapping_type) for member in json_type]
        if "object" in members:
            return "object"
        kind = " | ".join(dict.fromkeys(members))
    else:
        return "object"
    if (
        schema.get("nullable") is True
        and kind not in ("object", "None")
        and "None" not in _split_top_level_union(kind)
    ):
        kind = f"{kind} | None"
    return kind


def _parameter(
    name: object, schema: object, *, required: bool, mapping_type: str = "Mapping"
) -> str | None:
    """One keyword parameter's declaration, or None when ``name`` is not an identifier."""

    if not isinstance(name, str) or not _is_identifier(name):
        return None
    kind = _parameter_type(schema, mapping_type=mapping_type)
    return f"{name}: {kind}" if required else f"{name}: {kind} = ..."


def _is_identifier(name: str) -> bool:
    return name.isidentifier() and not keyword.iskeyword(name)


def _description(
    signatures: Sequence[_Signature],
    limits: ScriptLimits,
    *,
    result_prefix: str,
    discoverable: bool = False,
    unified_discovery: bool = False,
    mcp_proxy: bool = False,
    proxy_targets: tuple[str, ...] = (),
) -> str:
    """Describe the tool, naming the tools a script may call.

    Each listed tool is also offered directly, so the model already has its full
    schema; repeating every signature here would resend it on every request. The
    declarations still reach the sandbox, which type-checks scripts against them.
    With ``discoverable``, MCP tools found on demand are callable too, unlisted.
    """

    lines = [
        "Run type-checked sandbox Python. Output is what you print and the last expression. "
        "Use for large results, batches or dependent reads. Call async functions by exact "
        "name with keyword arguments only. No tools module, files, network or third-party "
        "packages. Prefer comprehensions and f-strings. Import json, re or asyncio as needed.",
        "For a first match, build a list and use `matches[0] if matches else None`. "
        "Avoid next(generator) because generator expressions produce lists here.",
        "Tools return text or typed structured data. Use the named function when available. "
        "Direct text can become a dict in Python. Slice the list field, never the dict. "
        "For a text preview use str(data)[:200]. Only use json.loads for "
        f"documented JSON. Text up to {_kib(SCRIPT_RESULT_LIMITS.max_bytes)}. "
        f"`{INCOMPLETE_MARKER}` means partial.",
        "A failed tool raises RuntimeError. To inspect errors use "
        f"`await {result_prefix}NAME(...)` with the same arguments. Check ok, value, error, "
        "recovery_hint and shell exit_code. Never retry unchanged invalid arguments.",
        "Keep full results in local variables. Filter, verify and finish dependent reads "
        "in one script. Avoid fetching the same page twice unless freshness matters. "
        "Between scripts save only small IDs, counts or short summaries with "
        "`await store(key, value)` (64 KiB JSON per value). Reuse with `await load(key)` "
        "(KeyError if missing). Never store pages. For optional state "
        "`await try_store(key, value)` returns False on capacity overflow.",
        "State commits only on script success. Each child requires normal permissions and "
        "approval. External effects are not rolled back. Check completed calls before retrying.",
        "Group independent reads with `await gather_settled(...)` to keep successes and "
        "RuntimeError values in order.",
        f"Limits: {limits.max_calls} external calls, {limits.wall_seconds:g} seconds and "
        f"{_kib(limits.max_printed_bytes)} combined printed/final output per script.",
    ]
    if mcp_proxy:
        condition = (
            "Use await NAME(...) for invocation=function. Only for invocation=mcp_call"
            if unified_discovery
            else "For MCP tool or parameter names that are invalid in Python"
        )
        lines.append(
            f"{condition} use mcp_call(name=..., arguments=...). "
            "`mcp_call` returns text, which is not necessarily JSON."
        )
        # A partial list would misroute omitted tools. Keep large catalogs in discovery.
        targets = ", ".join(proxy_targets)
        if (
            targets
            and len(targets) <= 256
            and all(
                name.isascii() and name.replace("-", "_").isidentifier() for name in proxy_targets
            )
        ):
            lines.append(f"In this run mcp_call accepts only {targets}.")
    if unified_discovery:
        lines.extend(
            [
                "Use tool_search(query=...) for unknown names. Reuse match details or call "
                "tool_describe(name=...) for missing details. Both also work in scripts. "
                "Check required_args and script_receives. Follow schema_path for omitted schemas. "
                "Copy exact names from search results. Search again for missing names.",
                "Example: hits = await tool_search(query='issues')\n"
                "[t['name'] for t in hits['tools']]",
                "For concurrency, error fields, state and Python limitations see "
                "tool_describe(name='codemode').",
            ]
        )
        return "\n".join(lines)
    lines.extend([SCRIPT_GUIDE, "Callable tools:", *_grouped_names(s.name for s in signatures)])
    structured = [signature for signature in signatures if signature.result is not None]
    if structured:
        lines += [
            "",
            "These return their structured result instead of text, typed so a script "
            "using a field they lack fails its type check:",
            *(
                f"- {signature.name}: {signature.result.summary}"
                + (f" (preview `{signature.result.preview}`)" if signature.result.preview else "")
                for signature in structured
                if signature.result is not None
            ),
        ]
    if discoverable and not unified_discovery:
        lines += [
            "",
            "An eligible MCP tool that mcp_search finds is callable too, by its full name "
            "(such as mcp__server__tool_name), when that name and its parameters are "
            "Python identifiers. Calls by name are type-checked. mcp_describe shows a tool's "
            "parameter types, and what a script calling it receives when that is not text.",
        ]
    return "\n".join(lines)


def _kib(size: int) -> str:
    return f"{size // 1024} KiB"


def _grouped_names(names: Iterable[str]) -> list[str]:
    """One line per MCP server's tools, then one for the rest, in the given order."""

    groups: dict[str, list[str]] = {}
    for name in names:
        prefix, separator, tool = name.rpartition("__")
        if separator and prefix.startswith("mcp__"):
            groups.setdefault(f"{prefix}__", []).append(tool)
        else:
            groups.setdefault("", []).append(name)
    return [
        f"- {prefix}{{{', '.join(tools)}}}" if prefix else f"- {', '.join(tools)}"
        for prefix, tools in groups.items()
    ]
