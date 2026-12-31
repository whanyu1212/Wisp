"""Run one codemode script in monty, Pydantic's Python sandbox.

The script runs in a monty worker process with no filesystem, environment, network
or imports beyond monty's own small standard library. Its only way out is the async
functions it is given. Every limit here is on by default: monty bounds the
script's own computing time, memory and number of calls, and a wall-clock deadline
here bounds the whole run, tool calls included. Leaving the deadline, or cancelling
the run, kills the worker and cancels every tool call still running: monty starts
each call as its own task, which would otherwise outlive the script.
"""

from __future__ import annotations

import ast
import importlib.util
import json
import math
import os
import re
import site
import sys
import sysconfig
from collections.abc import Awaitable, Callable, Collection, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

import anyio
from typing_extensions import TypeAliasType

ScriptFunction = TypeAliasType("ScriptFunction", Callable[..., Awaitable[object]])
ScriptFailure = TypeAliasType(
    "ScriptFailure",
    Literal["unavailable", "internal", "syntax", "type", "runtime", "limit", "timeout"],
)


@dataclass(frozen=True, slots=True)
class ScriptLimits:
    """The bounds a script runs under.

    Attributes:
        wall_seconds (float): Shared script wall-clock limit, paused while an
            interactive human approval prompt is open (including any sibling host
            calls running concurrently during that wait).
        compute_seconds (float): The script's own computing, not counting the time
            it waits for tool calls.
        memory_bytes (int): The script's heap.
        max_calls (int): External calls, including tools and state helpers.
        max_printed_bytes (int): Combined UTF-8 print and final-value output retained.
    """

    wall_seconds: float = 120.0
    compute_seconds: float = 10.0
    memory_bytes: int = 128 * 1024 * 1024
    max_calls: int = 200
    max_printed_bytes: int = 1024 * 1024


@dataclass(frozen=True, slots=True)
class ScriptRun:
    """How a script ended.

    Attributes:
        printed (str): What the script printed, up to the point it ended.
        value (str | None): Its final expression, as text; None when it had none.
        failure (ScriptFailure | None): Why it failed, or None when it finished.
        error (str | None): The failure's message, for the model to act on.
    """

    printed: str
    value: str | None = None
    failure: ScriptFailure | None = None
    error: str | None = None


def _scripts_directory(origin: str) -> Path | None:
    """Match the client to its installation before importing any Python code."""

    schemes = [sysconfig.get_default_scheme()]
    if site.ENABLE_USER_SITE:
        schemes.append(sysconfig.get_preferred_scheme("user"))
    for scheme in schemes:
        for name in ("platlib", "purelib"):
            library = Path(sysconfig.get_path(name, scheme=scheme))
            if Path(origin) == library / "pydantic_monty" / "__init__.py":
                return Path(sysconfig.get_path("scripts", scheme=scheme))
    return None


def worker_path() -> Path | None:
    """Check the client and worker without executing a script or searching PATH.

    Returns:
        Path | None: The absolute override or matching installation's executable.
    """
    try:
        spec = importlib.util.find_spec("pydantic_monty")
        if spec is None or not spec.origin:
            return None
        scripts = _scripts_directory(spec.origin)
        if scripts is None:
            return None
        override = os.environ.get("MONTY_BIN")
        worker = (
            Path(override) if override else scripts / ("monty.exe" if os.name == "nt" else "monty")
        )
        if not (worker.is_absolute() and worker.is_file() and os.access(worker, os.X_OK)):
            return None

        import pydantic_monty as client

        # A partial client must not displace direct tools in codemode-only sessions.
        required = (
            client.AsyncMonty,
            client.CollectString,
            client.MontyError,
            client.MontyRuntimeError,
            client.MontySyntaxError,
            client.MontyTypingError,
            client.ResourceLimits,
        )
    except (ImportError, OSError, AttributeError, ValueError, SyntaxError):
        return None
    return worker if all(map(callable, required)) else None


_GENERATOR_HINT = (
    "In codemode, generator expressions evaluate as lists. "
    "Use `matches[0] if matches else None` or `next(iter(matches), None)` for a list. "
    "Use `[x for ...][0]` only for a guaranteed match."
)


async def _generator_preflight(code: str) -> ScriptRun | None:
    """Reject a known iterator mismatch before scripts can dispatch any calls.

    Args:
        code (str): Candidate script. The worker remains authoritative for
            syntax, indirect calls and scripts too large for this extra check.

    Returns:
        ScriptRun | None: A diagnostic, or None to continue with Monty.
    """
    # Bound the optional parser separately from Monty and keep untrusted AST
    # construction off the host stack. Only send source as data on stdin.
    if len(code) > 65_536 or "for" not in code or not re.search(r"\bnext\b", code):
        return None
    checker = Path(__file__).with_name("_generator_check.py")
    try:
        result = await anyio.run_process(
            [sys.executable, "-I", "-S", "-B", checker],
            env={},
            input=code.encode("utf-8"),
            check=False,
        )
    except (OSError, UnicodeEncodeError):
        return None
    if result.returncode or not result.stdout.strip().isdigit():
        return None
    line = int(result.stdout)
    if not line:
        return None
    return ScriptRun(
        printed="",
        failure="type",
        error=f"error[generator-not-iterator]: main.py:{line}: {_GENERATOR_HINT}",
    )


class _ScriptDeadline:
    """Ref-counted pause for a script's wall-clock cancel scope."""

    def __init__(self, scope: anyio.CancelScope) -> None:
        self._scope = scope
        self._paused = 0
        self._remaining = 0.0
        self._closed = False

    @contextmanager
    def pause(self) -> Iterator[None]:
        """Suspend the wall-clock deadline while awaiting interactive human approval."""

        if self._closed or self._scope.cancel_called:
            yield
            return
        if self._paused == 0:
            remaining = self._scope.deadline - anyio.current_time()
            if remaining <= 0:
                yield
                return
            self._remaining = remaining
            self._scope.deadline = math.inf
        self._paused += 1
        try:
            yield
        finally:
            self._paused -= 1
            if self._paused == 0 and not self._closed and not self._scope.cancel_called:
                self._scope.deadline = anyio.current_time() + self._remaining

    def close(self) -> None:
        """Stop late tasks from mutating an exited cancel scope."""

        self._closed = True


_SCRIPT_DEADLINE: ContextVar[_ScriptDeadline | None] = ContextVar(
    "wisp_script_deadline", default=None
)


@contextmanager
def pause_script_deadline() -> Iterator[None]:
    """Pause the enclosing script's shared wall-clock deadline while awaiting approval.

    Suspends the active `CancelScope` deadline for the entire script until all
    overlapping pauses exit, leaving outer cancellation immediately effective.
    """

    deadline = _SCRIPT_DEADLINE.get()
    if deadline is None:
        yield
        return
    with deadline.pause():
        yield


async def run_script(
    code: str,
    *,
    functions: Mapping[str, ScriptFunction],
    stubs: str,
    limits: ScriptLimits,
    helpers: str = "",
) -> ScriptRun:
    """Type-check ``code`` against ``stubs``, then run it with ``functions``.

    Args:
        code (str): The script. Its last expression, if any, is its value.
        functions (Mapping[str, ScriptFunction]): The async functions the script
            may call, by name; each returns the text of one tool call.
        stubs (str): Python declarations of ``functions``, which the script is
            type-checked against before anything runs.
        limits (ScriptLimits): The bounds it runs under.
        helpers (str): The caller's own Python, run in the sandbox before ``code``
            so the script can use what it defines. It runs on its own, so the
            script's line numbers still start at 1.

    Returns:
        ScriptRun: What it printed and returned, or why it failed. A failure inside
        the script, such as an exception it did not catch, is a result, not an
        exception. So is ``helpers`` failing to load, as `internal`: that is the
        caller's fault, not the script's, and the script does not run.

    Raises:
        anyio.get_cancelled_exc_class(): When the caller is cancelled; the worker is
            killed first.
    """

    worker = worker_path()
    if worker is None:
        return ScriptRun(
            printed="",
            failure="unavailable",
            error="Monty worker unavailable. Check MONTY_BIN and run wisp mcp check-codemode.",
        )
    from pydantic_monty import (
        AsyncMonty,
        CollectString,
        MontyError,
        MontyRuntimeError,
        MontySyntaxError,
        MontyTypingError,
        ResourceLimits,
    )

    calls = _ScriptCalls()
    printed = CollectString(max_bytes=limits.max_printed_bytes)
    resource_limits = ResourceLimits(
        max_feed_duration_secs=limits.compute_seconds,
        max_memory=limits.memory_bytes,
        max_suspensions=limits.max_calls,
    )
    try:
        with anyio.fail_after(limits.wall_seconds) as scope:
            deadline = _ScriptDeadline(scope)
            token = _SCRIPT_DEADLINE.set(deadline)
            try:
                if "next" not in functions:
                    if failure := await _generator_preflight(code):
                        return failure
                async with AsyncMonty(binary_path=worker) as pool:
                    async with pool.checkout(
                        limits=resource_limits, type_check=True, type_check_stubs=stubs
                    ) as session:
                        if helpers:
                            try:
                                await session.feed_run(helpers)
                            except (MontySyntaxError, MontyTypingError, MontyRuntimeError) as exc:
                                # Only the helpers' own code failing. A worker that
                                # crashed or was refused is reported like any other run.
                                return ScriptRun(printed="", failure="internal", error=str(exc))
                        value = await session.feed_run(
                            code,
                            external_lookup={
                                name: calls.guarded(function)
                                for name, function in functions.items()
                            },
                            print_callback=printed,
                        )
            finally:
                deadline.close()
                _SCRIPT_DEADLINE.reset(token)
    except TimeoutError:
        return ScriptRun(
            printed=printed.output,
            failure="timeout",
            error=f"The script did not finish within {limits.wall_seconds:g} seconds.",
        )
    except MontySyntaxError as exc:
        return ScriptRun(printed="", failure="syntax", error=str(exc))
    except MontyTypingError as exc:
        return ScriptRun(
            printed="",
            failure="type",
            error=_type_error_message(exc.display(), functions=functions, stubs=stubs),
        )
    except MontyError as exc:
        reached = _reached_limit(str(exc), limits)
        if reached is not None:
            return ScriptRun(printed=printed.output, failure="limit", error=reached)
        return ScriptRun(
            printed=printed.output, failure="runtime", error=_runtime_error_message(str(exc))
        )
    finally:
        calls.end()
    return _bounded_output(printed.output, _as_text(value), limits.max_printed_bytes)


def _bounded_output(printed: str, value: str | None, max_bytes: int) -> ScriptRun:
    """Retain a UTF-8 prefix when prints and the final value exceed the output cap."""

    body = "\n".join(part for part in (printed.rstrip("\n"), value) if part)
    encoded = body.encode("utf-8")
    if len(encoded) <= max_bytes:
        return ScriptRun(printed=printed, value=value)
    return ScriptRun(
        printed=encoded[:max_bytes].decode("utf-8", errors="ignore"),
        failure="limit",
        error=(
            f"The script produced more than {max_bytes} output bytes. "
            "Only the retained prefix is recoverable; later output was not saved. "
            "Filter large results inside the script."
        ),
    )


class _ScriptCalls:
    """The tool calls one script has running, so its end can cancel them."""

    def __init__(self) -> None:
        self._running: set[anyio.CancelScope] = set()
        self._ended = False

    def guarded(self, function: ScriptFunction) -> ScriptFunction:
        """Wrap ``function`` so a call still running when the script ends is cancelled."""

        async def call(*args: object, **kwargs: object) -> object:
            if self._ended:
                raise RuntimeError("The script has ended")
            with anyio.CancelScope() as scope:
                self._running.add(scope)
                try:
                    return await function(*args, **kwargs)
                finally:
                    self._running.discard(scope)
            raise RuntimeError("The script ended before this call finished")

        return call

    def end(self) -> None:
        """Refuse new calls and cancel the running ones."""

        self._ended = True
        for scope in tuple(self._running):
            scope.cancel()


def _reached_limit(error: str, limits: ScriptLimits) -> str | None:
    """Describe the limit that ended a script, or None when the error is the script's own.

    monty reports its limits as Python exceptions in the script, worded in its own
    terms: the print cap is a MemoryError and the call cap a "suspension limit". The
    model reads the limit in the tool's terms instead. A script could raise one of
    these messages itself; it then reads as a limit, which is harmless.
    """

    # Both caps are reported as "memory limit exceeded: N bytes > CAP bytes".
    if error.startswith("MemoryError") and error.endswith(f"> {limits.max_printed_bytes} bytes"):
        return (
            f"The script printed more than {limits.max_printed_bytes} bytes. "
            "Only the retained prefix is recoverable; later output was not saved. "
            "Print less: filter large results in the script."
        )
    if error.startswith("RuntimeError: suspension limit"):
        return f"The script made more than {limits.max_calls} tool calls."
    if error.startswith("TimeoutError: feed time limit"):
        return (
            f"The script computed for more than {limits.compute_seconds:g} seconds, "
            "not counting tool calls."
        )
    if error.startswith("MemoryError: memory limit"):
        return f"The script used more than {limits.memory_bytes // (1024 * 1024)} MiB of memory."
    return None


_BUILTIN_HINTS = {
    "map": "Use a comprehension, e.g. [str(x) for x in items].",
    "filter": "Use a comprehension with a condition, e.g. [x for x in items if x].",
    "getattr": 'Use direct attribute access or, for a dict, row.get("id").',
    "hasattr": 'For a dict, test membership with "id" in row.',
    "vars": "Use documented fields directly. For a dict, inspect list(row.keys()).",
    "dir": "Use documented fields directly. For a dict, inspect list(row.keys()).",
}
_STDLIB_IMPORT_MODULES = frozenset(
    {
        "asyncio",
        "collections",
        "datetime",
        "functools",
        "itertools",
        "json",
        "math",
        "re",
        "typing",
    }
)
_TEXT_DICT_ATTRS = frozenset({"get", "keys", "items", "values"})
_TEXT_NOT_DICT_HINT = (
    "This value is text (`str`), not a dict. Check `script_receives` from discovery; "
    "use the named async tool function for structured results, or `json.loads(...)` only "
    "when the tool documents JSON."
)
_NONE_SUBSCRIPT_ERROR = (
    "error[not-subscriptable]: Cannot subscript object of type `None` with no `__getitem__` method"
)
_NONE_SUBSCRIPT_HINT = (
    "This value can be `None`; narrow with `is not None` before indexing "
    "(filtering into a list earlier does not narrow its element type in later loops)."
)
_ASSIGN_TO_FUNCTION = re.compile(r"is not assignable to `def ([A-Za-z_][A-Za-z0-9_]*)\(")
_UNRESOLVED_MODULE = re.compile(
    r"^error\[(?:unresolved-import|import-not-found)\]: Cannot resolve imported module `([^`]+)`$"
)
_STR_ATTR_ERROR = re.compile(
    r"^error\[unresolved-attribute\]: Object of type `str` has no attribute `([^`]+)`$"
)
_UNKNOWN_TYPED_DICT_KEY = re.compile(
    r"^error\[invalid-key\]: Unknown key .+ for TypedDict `([^`]+)`$"
)
_MAX_STUB_LINE_CHARS = 8_192
_MAX_HINT_KEYS = 16
_MAX_HINT_KEY_CHARS = 40
_RUNTIME_STR_ATTR_ERROR = re.compile(r"^AttributeError: 'str' object has no attribute '([^']+)'$")


def _typed_dict_keys(stubs: str, name: str) -> tuple[tuple[str, ...], bool]:
    """Extract declared keys for a generated `TypedDict` stub line.

    Args:
        stubs (str): Stub declarations passed to Monty's type checker.
        name (str): Exact `TypedDict` identifier reported in the diagnostic.

    Returns:
        tuple[tuple[str, ...], bool]: Printable bounded key names and whether
        additional keys were omitted.
    """
    prefix = f"{name} = TypedDict({name!r}, {{"
    line = next((row for row in stubs.splitlines() if row.startswith(prefix)), None)
    if line is None or len(line) > _MAX_STUB_LINE_CHARS:
        return (), False
    try:
        tree = ast.parse(line, mode="exec")
    except SyntaxError:
        return (), False
    match tree.body:
        case [ast.Assign(value=ast.Call(args=[_, ast.Dict(keys=key_nodes)]))]:
            pass
        case _:
            return (), False
    all_keys = [
        node.value
        for node in key_nodes
        if isinstance(node, ast.Constant) and isinstance(node.value, str)
    ]
    printable = [k for k in all_keys if k.isprintable() and len(k) <= _MAX_HINT_KEY_CHARS]
    shown = tuple(printable[:_MAX_HINT_KEYS])
    return shown, len(shown) < len(all_keys)


def _type_error_hint(first: str, functions: Collection[str], stubs: str = "") -> str | None:
    """Match high-precision Monty type diagnostics to an actionable hint.

    Args:
        first (str): Leading diagnostic line from Monty's type checker.
        functions (Collection[str]): Names of pre-bound async functions in this script.
        stubs (str): Stub declarations passed to Monty's type checker.

    Returns:
        str | None: A targeted recovery hint, or None when no rule applies.
    """

    prefix = "error[unresolved-reference]: Name `"
    suffix = "` used when not defined"
    if first.startswith(prefix) and first.endswith(suffix):
        name = first.removeprefix(prefix).removesuffix(suffix)
        if name in _BUILTIN_HINTS:
            return _BUILTIN_HINTS[name]
        if name in _STDLIB_IMPORT_MODULES:
            return f"Add `import {name}` at the top of the script."
        return None
    if match := _UNRESOLVED_MODULE.match(first):
        module = match.group(1)
        if module in functions:
            return (
                f"`{module}` is already a pre-bound async function; do not import it. "
                f"Call `await {module}(...)` directly."
            )
        if module.split(".", 1)[0] in {"functions", "tools"}:
            return (
                "There is no `tools` or `functions` module. Exposed tools are pre-bound globals; "
                "call `await <tool_name>(...)` directly without importing."
            )
        return (
            "Check the module name. Only a subset of the standard library is available. "
            "Use exposed tools for external access."
        )
    if first.startswith("error[invalid-assignment]: "):
        if match := _ASSIGN_TO_FUNCTION.search(first):
            target = match.group(1)
            if target in functions:
                return (
                    f"`{target}` is a pre-bound tool function; do not assign to it. "
                    "Choose a different variable name."
                )
        return None
    if match := _STR_ATTR_ERROR.match(first):
        if match.group(1) in _TEXT_DICT_ATTRS:
            return _TEXT_NOT_DICT_HINT
    if first == _NONE_SUBSCRIPT_ERROR:
        return _NONE_SUBSCRIPT_HINT
    if stubs and (match := _UNKNOWN_TYPED_DICT_KEY.match(first)):
        typed_dict = match.group(1)
        if typed_dict.isidentifier():
            keys, truncated = _typed_dict_keys(stubs, typed_dict)
            if keys:
                suffix = ", ..." if truncated else ""
                return f"Available keys for `{typed_dict}`: {', '.join(keys)}{suffix}."
    return None


def _type_error_message(error: str, *, functions: Collection[str] = (), stubs: str = "") -> str:
    """Offer a checked alternative for the leading diagnostic, ignoring source excerpts.

    Args:
        error (str): Monty's rendered type diagnostics.
        functions (Collection[str]): Names of pre-bound async functions in this script.
        stubs (str): Stub declarations passed to Monty's type checker.

    Returns:
        str: The diagnostics with a hint after the first line when recognized.
    """
    first, separator, remaining = error.partition("\n")
    hint = _type_error_hint(first, functions, stubs)
    if not hint:
        return error
    return f"{first}\nCodemode hint: {hint}{separator}{remaining}"


def _runtime_error_message(error: str) -> str:
    """Attach actionable sandbox hints to known Monty runtime divergences."""

    if error.startswith("json.JSONDecodeError:"):
        return (
            f"{error} Check the text format and completeness before json.loads. "
            "Use try/except ValueError to keep the original text when parsing fails."
        )
    if "TypeError: 'list' object is not an iterator" in error:
        return f"{error} {_GENERATOR_HINT}"
    if match := _RUNTIME_STR_ATTR_ERROR.match(error):
        if match.group(1) in _TEXT_DICT_ATTRS:
            return f"{error} {_TEXT_NOT_DICT_HINT}"
    if error == "AttributeError: 'list' object has no attribute '__len__'":
        return f"{error} Use len(value) instead of value.__len__()."
    return error


def _as_text(value: object) -> str | None:
    """The script's final value as the model reads it: text, or JSON for data."""

    if value is None:
        return None
    if isinstance(value, str):
        return value
    try:
        return json.dumps(value, ensure_ascii=False, default=_json_default)
    except (TypeError, ValueError):
        return repr(value)


def _json_default(value: object) -> str:
    """Text for a value JSON has no form for.

    An exception keeps its class, so an error a script returned among its results,
    as `gather_settled` gives them, does not read as one of the results.
    """

    if isinstance(value, BaseException):
        return f"{type(value).__name__}: {value}"
    return str(value)
