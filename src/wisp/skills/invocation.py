"""Explicit Agent Skill prompt invocation and expansion."""

from __future__ import annotations

import hashlib
import re
import shlex
from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from pathlib import Path

import anyio

from wisp.skills.loading import load_plugin_command_body, load_skill_resource
from wisp.skills.models import (
    MAX_SKILL_SEGMENT_LENGTH,
    SKILL_NAME_PATTERN,
    SKILL_SEGMENT_PATTERN,
    SkillCatalog,
    SkillEntry,
    SkillInvocationEvidence,
)
from wisp.skills.prompt import format_plugin_command_content, format_skill_content
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError
from wisp.tools.truncation import TruncatedText, truncate_text

_SKILL_INVOCATION = re.compile(
    rf"^/skill:(?P<name>{SKILL_NAME_PATTERN[1:-1]})(?:(?:[ \t]+|\r?\n)(?P<request>[\s\S]*))?$"
)
_PLUGIN_COMMAND_INVOCATION = re.compile(
    rf"^/(?P<plugin>{SKILL_SEGMENT_PATTERN}):(?P<command>{SKILL_SEGMENT_PATTERN})"
    r"(?:(?:[ \t]+|\r?\n)(?P<request>[\s\S]*))?$"
)
_PLUGIN_VAR_TOKEN = re.compile(r"\$\{(CLAUDE_PLUGIN_ROOT|CLAUDE_PLUGIN_DATA)\}")
_INTERPOLATION_TOKEN = re.compile(
    r"\$\{(CLAUDE_PLUGIN_ROOT|CLAUDE_PLUGIN_DATA)\}|\$(ARGUMENTS|[1-9][0-9]*)\b"
)
_EXPANSION_HEADER = "[WISP EXPLICIT SKILL]"
_COMMAND_EXPANSION_HEADER = "[WISP PLUGIN COMMAND]"


@dataclass(frozen=True, slots=True)
class ParsedSkillInvocation:
    """One syntactically valid explicit invocation before resource loading."""

    name: str
    original_content: str
    request: str


@dataclass(frozen=True, slots=True)
class ParsedPluginCommandInvocation:
    """One syntactically valid explicit plugin command directive."""

    name: str
    original_content: str
    request: str


def parse_skill_invocation(content: str) -> ParsedSkillInvocation | None:
    """Parse a complete leading ``/skill:<name>`` directive."""

    match = _SKILL_INVOCATION.fullmatch(content)
    if match is None:
        return None
    name = match.group("name")
    if any(len(segment) > MAX_SKILL_SEGMENT_LENGTH for segment in name.split(":")):
        return None
    return ParsedSkillInvocation(
        name=name,
        original_content=content,
        request=match.group("request") or "",
    )


def parse_plugin_command_invocation(content: str) -> ParsedPluginCommandInvocation | None:
    """Parse a complete leading ``/<plugin>:<command>`` directive."""

    match = _PLUGIN_COMMAND_INVOCATION.fullmatch(content)
    if match is None:
        return None
    plugin = match.group("plugin")
    command = match.group("command")
    if plugin == "skill":
        return None
    if len(plugin) > MAX_SKILL_SEGMENT_LENGTH or len(command) > MAX_SKILL_SEGMENT_LENGTH:
        return None
    return ParsedPluginCommandInvocation(
        name=f"{plugin}:{command}",
        original_content=content,
        request=match.group("request") or "",
    )


def _split_positional_arguments(request: str) -> list[str]:
    if not request.strip():
        return []
    try:
        return shlex.split(request)
    except ValueError:
        return request.split()


def _bounded_substitute(
    text: str,
    *,
    pattern: re.Pattern[str],
    replacer: Callable[[re.Match[str]], str],
    max_bytes: int,
    max_lines: int,
) -> TruncatedText:
    byte_limit = max(0, max_bytes)
    line_limit = max(0, max_lines)
    if line_limit == 0 or byte_limit == 0:
        return truncate_text(text, max_bytes=byte_limit, max_lines=line_limit)

    parts: list[str] = []
    acc_bytes = 0
    acc_lines = 0
    overflowed = False
    pos = 0

    def _append_chunk(chunk: str) -> bool:
        nonlocal acc_bytes, acc_lines, overflowed
        if not chunk:
            return True
        chunk_bytes = len(chunk.encode("utf-8"))
        chunk_lines = chunk.count("\n")
        if acc_bytes + chunk_bytes > byte_limit:
            parts.append(chunk[: (byte_limit - acc_bytes) + 1])
            overflowed = True
            return False
        parts.append(chunk)
        acc_bytes += chunk_bytes
        acc_lines += chunk_lines
        if acc_lines > line_limit:
            overflowed = True
            return False
        return True

    for match in pattern.finditer(text):
        if not _append_chunk(text[pos : match.start()]):
            pos = match.start()
            break
        if not _append_chunk(replacer(match)):
            pos = match.end()
            break
        pos = match.end()
    else:
        _append_chunk(text[pos:])

    bounded = truncate_text("".join(parts), max_bytes=byte_limit, max_lines=line_limit)
    return TruncatedText(text=bounded.text, truncated=bounded.truncated or overflowed)


def _replace_plugin_var(
    match: re.Match[str],
    *,
    plugin_root: Path | None,
    plugin_data: Path | None,
) -> str:
    env_var = match.group(1)
    if env_var == "CLAUDE_PLUGIN_ROOT":
        return str(plugin_root) if plugin_root is not None else match.group(0)
    if env_var == "CLAUDE_PLUGIN_DATA":
        return str(plugin_data) if plugin_data is not None else match.group(0)
    return match.group(0)


def interpolate_plugin_variables(
    text: str,
    *,
    entry: SkillEntry,
    max_bytes: int,
    max_lines: int,
) -> TruncatedText:
    """Substitute ``${CLAUDE_PLUGIN_ROOT}`` and ``${CLAUDE_PLUGIN_DATA}`` for plugin skills."""

    if entry.source not in {"user:plugin", "project:plugin"}:
        return TruncatedText(text=text, truncated=False)
    return _bounded_substitute(
        text,
        pattern=_PLUGIN_VAR_TOKEN,
        replacer=partial(
            _replace_plugin_var,
            plugin_root=entry.plugin_root,
            plugin_data=entry.plugin_data,
        ),
        max_bytes=max_bytes,
        max_lines=max_lines,
    )


def _interpolate_plugin_template(
    text: str,
    *,
    request: str,
    plugin_root: Path | None,
    plugin_data: Path | None,
    max_bytes: int,
    max_lines: int,
) -> TruncatedText:
    positional = _split_positional_arguments(request)

    def _replace(match: re.Match[str]) -> str:
        if match.group(1) is not None:
            return _replace_plugin_var(match, plugin_root=plugin_root, plugin_data=plugin_data)
        arg_token = match.group(2)
        if arg_token == "ARGUMENTS":
            return request
        if not positional or len(arg_token) > len(str(len(positional))):
            return ""
        index = int(arg_token)
        return positional[index - 1] if 1 <= index <= len(positional) else ""

    return _bounded_substitute(
        text,
        pattern=_INTERPOLATION_TOKEN,
        replacer=_replace,
        max_bytes=max_bytes,
        max_lines=max_lines,
    )


async def expand_skill_invocation(
    content: str,
    *,
    catalog: SkillCatalog,
    context: ToolContext,
) -> tuple[str, SkillInvocationEvidence | None]:
    """Resolve and expand an explicit invocation from one catalog snapshot."""

    invocation = parse_skill_invocation(content)
    if invocation is None:
        return content, None
    entry = catalog.get(invocation.name)
    if entry is None:
        available = ", ".join(catalog.names()) or "none"
        raise ToolError(f"Unknown skill {invocation.name!r}; available skills: {available}")
    resource = await anyio.to_thread.run_sync(
        partial(load_skill_resource, entry, None, context=context),
        abandon_on_cancel=True,
    )
    content_sha256 = hashlib.sha256(resource.text.encode("utf-8")).hexdigest()
    if entry.source in {"user:plugin", "project:plugin"}:
        rendered = _interpolate_plugin_template(
            resource.text,
            request=invocation.request,
            plugin_root=entry.plugin_root,
            plugin_data=entry.plugin_data,
            max_bytes=max(0, context.max_output_bytes),
            max_lines=max(0, context.max_output_lines),
        )
        rendered_text = rendered.text
        instructions_truncated = resource.truncated or rendered.truncated
    else:
        rendered_text = resource.text
        instructions_truncated = resource.truncated
    evidence = SkillInvocationEvidence(
        name=entry.name,
        original_content=invocation.original_content,
        request=invocation.request,
        content_sha256=content_sha256,
        instructions_truncated=instructions_truncated,
    )
    request = invocation.request or "Apply these skill instructions to the current task."
    skill_content = format_skill_content(
        name=entry.name,
        resource=resource.resource,
        content=rendered_text,
    )
    expanded = (
        f"{_EXPANSION_HEADER}\n"
        f"Skill: {entry.name}\n"
        f"Content-SHA256: {content_sha256}\n\n"
        f"{skill_content}\n\n"
        f"[USER REQUEST]\n{request}"
    )
    return expanded, evidence


async def expand_plugin_command_invocation(
    content: str,
    *,
    catalog: SkillCatalog,
    context: ToolContext,
) -> tuple[str, SkillInvocationEvidence | None]:
    """Resolve and expand an explicit ``/<plugin>:<command>`` directive."""

    invocation = parse_plugin_command_invocation(content)
    if invocation is None:
        return content, None
    entry = catalog.get_command(invocation.name)
    if entry is None:
        available = ", ".join(catalog.command_names()) or "none"
        raise ToolError(
            f"Unknown plugin command {invocation.name!r}; available plugin commands: {available}"
        )
    resource = await anyio.to_thread.run_sync(
        partial(load_plugin_command_body, entry, context=context),
        abandon_on_cancel=True,
    )
    content_sha256 = hashlib.sha256(resource.text.encode("utf-8")).hexdigest()
    rendered = _interpolate_plugin_template(
        resource.text,
        request=invocation.request,
        plugin_root=entry.plugin_root,
        plugin_data=entry.plugin_data,
        max_bytes=max(0, context.max_output_bytes),
        max_lines=max(0, context.max_output_lines),
    )
    evidence = SkillInvocationEvidence(
        name=entry.name,
        original_content=invocation.original_content,
        request=invocation.request,
        content_sha256=content_sha256,
        instructions_truncated=resource.truncated or rendered.truncated,
    )
    request = invocation.request or "Execute these command instructions for the current task."
    command_content = format_plugin_command_content(
        name=entry.name,
        resource=resource.resource,
        content=rendered.text,
    )
    expanded = (
        f"{_COMMAND_EXPANSION_HEADER}\n"
        f"Command: {entry.name}\n"
        f"Content-SHA256: {content_sha256}\n\n"
        f"{command_content}\n\n"
        f"[USER REQUEST]\n{request}"
    )
    return expanded, evidence


__all__ = [
    "ParsedPluginCommandInvocation",
    "ParsedSkillInvocation",
    "expand_plugin_command_invocation",
    "expand_skill_invocation",
    "interpolate_plugin_variables",
    "parse_plugin_command_invocation",
    "parse_skill_invocation",
]
