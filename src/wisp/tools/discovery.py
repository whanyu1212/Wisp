"""Ranking and schema guidance shared by the filtered tool catalogs."""

from __future__ import annotations

import difflib
import json
import re
from collections.abc import Iterable, Sequence
from typing import Protocol

from wisp.mcp.validation import McpSchemaMemory
from wisp.tools.base import Tool

_SCHEMA_TERMS = {"schema", "schemas", "fields", "operators", "filters"}
_LOOKUP_TERMS = {"read", "get", "retrieve", "lookup", "id", "identifier"}
_WORD = re.compile(r"[^\W_]+")
_BOUNDARY = re.compile(r"(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])")


def _tokens(text: str) -> tuple[str, ...]:
    return tuple(_WORD.findall(_BOUNDARY.sub(" ", text).casefold()))


def _words(text: str) -> set[str]:
    return set(_tokens(text))


def _body(description: str) -> str:
    return re.sub(r"^MCP server [a-z0-9-]+: ", "", description).lstrip()


def tool_summary(description: str) -> str:
    """Return the first nonblank line after the MCP adapter prefix."""

    return (_body(description).splitlines() or [""])[0].strip()


def suggest_tool_names(
    query: str,
    names: Sequence[str],
    ranked: Sequence[str] = (),
    *,
    limit: int = 3,
) -> tuple[str, ...]:
    """Return close tool names from an already-permitted catalog.

    Prefers case-folded string-similarity matches (catching typos even when many
    tools share a server/verb prefix), then fills remaining slots from ``ranked``.

    Args:
        query (str): Missing or mistyped tool name provided by the caller.
        names (Sequence[str]): Permitted tool names eligible to suggest.
        ranked (Sequence[str]): Optional secondary ranked matches constrained to ``names``.
        limit (int): Maximum number of suggestions to return.

    Returns:
        tuple[str, ...]: Up to ``limit`` deduplicated permitted tool names.
    """

    if not query.strip() or not names or limit <= 0:
        return ()
    folded_to_name: dict[str, str] = {}
    for candidate in names:
        folded_to_name.setdefault(candidate.casefold(), candidate)
    allowed = set(names)
    close = [
        folded_to_name[match]
        for match in difflib.get_close_matches(
            query.casefold(), list(folded_to_name), n=limit, cutoff=0.5
        )
    ]
    filtered_ranked = [candidate for candidate in ranked if candidate in allowed][:limit]
    return tuple(dict.fromkeys((*close, *filtered_ranked)))[:limit]


def unknown_tool_hint(
    query: str,
    names: Sequence[str],
    ranked: Sequence[str] = (),
    *,
    fallback: str,
    limit: int = 3,
) -> str:
    """Format a bounded ``Did you mean`` recovery hint or ``fallback``.

    Args:
        query (str): Missing or mistyped tool name provided by the caller.
        names (Sequence[str]): Permitted tool names eligible to suggest.
        ranked (Sequence[str]): Optional secondary ranked matches constrained to ``names``.
        fallback (str): Default hint appended after suggestions or used alone when
            no close suggestions fit within the 500-character bound.
        limit (int): Maximum number of suggestions to include.

    Returns:
        str: Recovery hint of at most 500 characters.
    """

    suggestions = suggest_tool_names(query, names, ranked, limit=limit)
    if not suggestions:
        return fallback
    hint = f"Did you mean: {', '.join(suggestions)}? {fallback}"
    return hint if len(hint) <= 500 else fallback


class ToolQuery:
    """Match exact names first, then words across naming conventions."""

    def __init__(self, query: str) -> None:
        self.exact = query.strip().casefold()
        self.tokens = _tokens(query)
        self.words = set(self.tokens)
        self.lookup = bool(self.words & _LOOKUP_TERMS)

    def score(self, tool: Tool, namespace: str, description: str) -> int:
        """Return zero for no match, leaving registration order as the tie breaker."""

        name = getattr(tool, "remote_name", tool.name)
        if self.exact == tool.name.casefold():
            return 20_000
        if self.exact == name.casefold():
            return 10_000
        tokens = _tokens(name)
        names = set(tokens)
        server = _words(namespace)
        summary = _words(_body(description))
        folded = tool.name.casefold()
        score = (
            5 * len(self.words & names)
            + 4 * len(self.words & server)
            + len(self.words & summary)
            + sum(word in folded for word in self.words)
        )
        if tokens and self.tokens == _tokens(namespace.removeprefix("mcp:")) + tokens:
            score += 6
        elif names and names <= self.words:
            score += 3
        if "describe" in names and self.words & _SCHEMA_TERMS and summary & _SCHEMA_TERMS:
            score += 9
        if "search" in names and "search" in self.words and "text" in self.words & summary:
            score += 3
        return score + self._lookup_score(tool, names, server, summary)

    def _lookup_score(
        self, tool: Tool, names: set[str], server: set[str], summary: set[str]
    ) -> int:
        # Generic retrieval endpoints often list their supported entity types
        # further down the description, after the by-ID lookup instructions.
        if self.lookup and "retrieve" in names:
            subjects = self.words - server - _LOOKUP_TERMS - {"by"}
            if subjects & (names | _words(_body(tool.description))):
                return 8 + 2 * ("id" in summary)
            if self.words & {"id", "identifier"} and "id" in summary:
                return 7
        return 0


class _Entry(Protocol):
    @property
    def tool(self) -> Tool: ...

    @property
    def connected(self) -> bool: ...


def _retrieves_subject(tool: Tool, candidate: Tool) -> bool:
    """Require evidence the lookup endpoint handles this list's subject."""

    if "retrieve" not in _words(getattr(candidate, "remote_name", "")):
        return False
    if "by id" not in tool_summary(candidate.description).casefold():
        return False
    subjects = _words(getattr(tool, "remote_name", "")) - {"list", "search", "filter"}
    supported = _words(_body(candidate.description))
    return bool(subjects) and all(
        word in supported or word.removesuffix("s") in supported for word in subjects
    )


def schema_guidance(
    tool: Tool, entries: Iterable[_Entry], memory: McpSchemaMemory | None = None
) -> tuple[str, ...]:
    """Highlight schema readers referenced by this tool in the same allowed catalog."""

    server = getattr(tool, "server_name", None)
    if not server:
        return ()
    references = set(
        re.findall(r"[\w-]+", _body(tool.description) + " " + json.dumps(dict(tool.input_schema)))
    )
    schema_reader = lookup = None
    discovered = None
    for entry in entries:
        candidate = entry.tool
        if (
            not entry.connected
            or candidate is tool
            or getattr(candidate, "server_name", None) != server
        ):
            continue
        remote = getattr(candidate, "remote_name", "")
        # Verified same-connection evidence takes precedence over prose references.
        if memory is not None and remote == "DescribeEntityTypes":
            if advice := memory.entity_hint(candidate, tool):
                discovered = advice
                schema_reader = candidate.name
        if not discovered and remote in references and "describe" in _words(remote):
            schema_reader = candidate.name
        if _retrieves_subject(tool, candidate):
            lookup = candidate.name
    if not schema_reader:
        return ()
    hint = (
        f"Check {schema_reader} for supported fields and filter operators before composing a query."
    )
    properties = tool.input_schema.get("properties")
    if isinstance(properties, dict) and "selectByType" in properties:
        hint += " Check each entity's fields separately before building selectByType."
    if lookup and isinstance(properties, dict) and "filter" in properties:
        hint += f" For known IDs, inspect {lookup}."
    return (hint, discovered) if discovered else (hint,)
