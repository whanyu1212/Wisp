"""Default Wisp capabilities registered through the extension API."""

from __future__ import annotations

import os
from typing import TYPE_CHECKING

from wisp.auth.storage import JsonAuthStore
from wisp.openai_compatible import OpenAICompatibleSettings
from wisp.providers.auth import StoredProviderAuthResolver
from wisp.providers.base import Provider
from wisp.providers.fake import FakeProvider
from wisp.retry import RetryPolicy
from wisp.runtime.api import ExtensionAPI
from wisp.runtime.builtin_commands import builtin_command_descriptors
from wisp.skills.tool import SkillTool
from wisp.tools.base import ToolExecutionMetadata, ToolPromptMetadata
from wisp.tools.builtin import builtin_tools
from wisp.tools.mcp_servers import (
    MCP_PROPOSAL_PROMPT,
    ListMcpServersTool,
    ProposeMcpServerChangeTool,
    ProposeMcpServerTool,
)
from wisp.tools.search.tools import native_walk_available
from wisp.tools.shell.supervisor import ProcessSupervisor

if TYPE_CHECKING:
    from wisp.providers.anthropic import AnthropicCacheTtl

_SEARCH_GUIDELINE = (
    "Prefer available read-only tools for lookups. Use grep with max_results, "
    "find for paths, ls for directories, and read with offset and limit for file ranges."
)
_PARALLEL_TOOL_EXECUTION = ToolExecutionMetadata(parallel_safe=True)
_PARALLEL_SAFE_TOOL_NAMES = frozenset({"ls", "read", "read_output"})
# grep and find only read, but the Python directory walk holds the GIL: on `src/`, a batch
# of 8 ran find 1.35x and grep up to 1.27x slower in parallel than one at a time. The native
# walk releases it: the same batch runs find 1.09x and literal grep 1.27x faster, and regex
# grep at most 1.16x slower, so they run in parallel only when it is available.
_NATIVE_WALK_PARALLEL_SAFE_TOOL_NAMES = frozenset({"find", "grep"})
_BUILTIN_TOOL_PROMPTS = {
    "read": ToolPromptMetadata(
        prompt_snippet="Use read with offset and limit instead of loading a large file at once.",
    ),
    "write": ToolPromptMetadata(
        prompt_snippet="Use write for intentional whole-file creation or replacement.",
    ),
    "edit": ToolPromptMetadata(
        prompt_snippet="Use edit for exact, uniquely matched replacements in an existing file.",
    ),
    "bash": ToolPromptMetadata(
        prompt_snippet=(
            "Use bash for commands; use start, poll, and cancel for retained "
            "long-running processes."
        ),
        guidelines=(
            "Timeouts are inconclusive. Nonzero exits signal failure unless documented otherwise. "
            "A standalone rg or grep exits 1 for no matches; don't repeat the same search.",
            "Before expensive checks, reuse recent setup evidence in this session. After a "
            "directory, dependency or environment change, check required programs with "
            "shutil.which or command -v in the same environment. Check the interpreter, "
            "offline cache and pinned Playwright executable as needed. For optional packages "
            "inspect the local manifest and installed tree. Do not install missing dependencies "
            "without authorization.",
            "Unless the project specifies otherwise, format only your edits when authorized, "
            "lint changed files, run focused tests, then run the required suite. For Rust, "
            "narrow by package and test filter first. Use operation=verify for independent "
            "foreground checks that fit the deadline.",
            "Keep edits separate from checks. Before inspect.getsource, check for native "
            "callables and prefer their docstring or signature.",
            "Run checks directly when possible. In bash use set -o pipefail before filtering "
            "check output; for finite output use sed -n '1,40p' instead of head, which can "
            "break the producer's pipe. Never hide failures with || true.",
        ),
    ),
    "read_output": ToolPromptMetadata(
        prompt_snippet=(
            "Use read_output to page through output a truncated result saved instead of "
            "rerunning the command."
        ),
    ),
    "grep": ToolPromptMetadata(guidelines=(_SEARCH_GUIDELINE,)),
    "find": ToolPromptMetadata(guidelines=(_SEARCH_GUIDELINE,)),
    "ls": ToolPromptMetadata(guidelines=(_SEARCH_GUIDELINE,)),
}


def activate(
    api: ExtensionAPI,
    *,
    auth_store: JsonAuthStore | None = None,
    retry_policy: RetryPolicy | None = None,
    codex_read_timeout_seconds: float | None = None,
    process_supervisor: ProcessSupervisor | None = None,
    openai_compatible: OpenAICompatibleSettings | None = None,
    anthropic_cache_ttl: AnthropicCacheTtl = "5m",
) -> None:
    """Register Wisp's baseline capabilities.

    Args:
        api (ExtensionAPI): Extension API receiving the registrations.
        auth_store (JsonAuthStore | None, optional): Credential store for provider
            authentication. Defaults to None.
        retry_policy (RetryPolicy | None, optional): Retry policy for provider
            requests. Defaults to None.
        codex_read_timeout_seconds (float | None, optional): Codex read-idle timeout.
            Defaults to the provider's 300-second limit.
        process_supervisor (ProcessSupervisor | None, optional): Supervisor for
            shell tools. Defaults to None.
        openai_compatible (OpenAICompatibleSettings | None, optional): Settings
            for an OpenAI-compatible endpoint. Defaults to None.
        anthropic_cache_ttl (AnthropicCacheTtl, optional): Anthropic prompt-cache
            lifetime. Defaults to "5m".
    """

    auth_resolver = StoredProviderAuthResolver(auth_store) if auth_store is not None else None
    # Every provider below imports a vendor SDK at module scope, and those imports
    # dominate cold start (~1.4 s for the set) even though a run selects at most one.
    # Registering factories keeps the names available while deferring each import to
    # the first request for that provider. `FakeProvider` has no SDK, so it stays
    # eager and keeps the offline path free of indirection.
    api.register_provider(FakeProvider())

    def _openai() -> Provider:
        from wisp.providers.openai import OpenAIProvider

        return OpenAIProvider(auth_resolver=auth_resolver, retry_policy=retry_policy)

    def _xai() -> Provider:
        from wisp.providers.xai import XAIProvider

        return XAIProvider(auth_resolver=auth_resolver, retry_policy=retry_policy)

    def _deepseek() -> Provider:
        from wisp.providers.deepseek import DeepSeekProvider

        return DeepSeekProvider(auth_resolver=auth_resolver, retry_policy=retry_policy)

    def _openai_codex() -> Provider:
        from wisp.providers.openai_codex import (
            DEFAULT_CODEX_READ_TIMEOUT_SECONDS,
            OpenAICodexProvider,
        )

        return OpenAICodexProvider(
            verbosity=os.environ.get("WISP_CODEX_VERBOSITY") or "medium",
            auth_resolver=auth_resolver,
            retry_policy=retry_policy,
            read_timeout_seconds=(
                codex_read_timeout_seconds
                if codex_read_timeout_seconds is not None
                else DEFAULT_CODEX_READ_TIMEOUT_SECONDS
            ),
        )

    def _anthropic() -> Provider:
        from wisp.providers.anthropic import AnthropicProvider

        return AnthropicProvider(
            auth_resolver=auth_resolver,
            retry_policy=retry_policy,
            cache_ttl=anthropic_cache_ttl,
        )

    def _google() -> Provider:
        from wisp.providers.google import GoogleProvider

        return GoogleProvider(auth_resolver=auth_resolver, retry_policy=retry_policy)

    api.register_provider_factory("openai", _openai)
    api.register_provider_factory("xai", _xai)
    api.register_provider_factory("deepseek", _deepseek)
    if openai_compatible is not None:
        settings = openai_compatible

        def _openai_compatible() -> Provider:
            from wisp.providers.openai_compatible import OpenAICompatibleProvider

            return OpenAICompatibleProvider(
                provider_name=settings.provider_name,
                base_url=settings.base_url,
                default_model=settings.default_model,
                requires_api_key=settings.requires_api_key,
                ca_bundle=settings.ca_bundle,
                auth_resolver=auth_resolver,
                retry_policy=retry_policy,
            )

        api.register_provider_factory(settings.provider_name, _openai_compatible)
    api.register_provider_factory("openai-codex", _openai_codex)
    api.register_provider_factory("anthropic", _anthropic)
    api.register_provider_factory("google", _google)
    parallel_safe_names = _PARALLEL_SAFE_TOOL_NAMES
    if native_walk_available():
        parallel_safe_names |= _NATIVE_WALK_PARALLEL_SAFE_TOOL_NAMES
    for tool in builtin_tools(process_supervisor=process_supervisor):
        api.register_tool(
            tool,
            execution=_PARALLEL_TOOL_EXECUTION if tool.name in parallel_safe_names else None,
            prompt=_BUILTIN_TOOL_PROMPTS.get(tool.name),
        )
    api.register_tool(SkillTool(), execution=_PARALLEL_TOOL_EXECUTION)
    api.register_tool(ListMcpServersTool(), execution=_PARALLEL_TOOL_EXECUTION)
    api.register_tool(ProposeMcpServerTool(), prompt=MCP_PROPOSAL_PROMPT)
    api.register_tool(ProposeMcpServerChangeTool())
    for command in builtin_command_descriptors():
        api.register_command(command)
