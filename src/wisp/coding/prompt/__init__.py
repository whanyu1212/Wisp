"""Public prompt-building API; start with builder.build_prompt_messages."""

from importlib import import_module
from typing import TYPE_CHECKING

from .git import GIT_CONTEXT_TIMEOUT_SECONDS
from .project_root import (
    PROJECT_CONTEXT_FILE_CANDIDATES,
    PROJECT_FILE_CANDIDATES,
    find_project_context_root,
    resolve_project_context_root,
)
from .repository_status import (
    MAX_GIT_STATUS_LINES,
    read_current_branch,
    read_repository_status,
)

# Launcher trust checks need project roots before a prompt or provider exists.
if TYPE_CHECKING:
    from .builder import (
        DEFAULT_TOOL_GUIDANCE_MAX_CHARS,
        assemble_custom_prompt,
        assemble_prompt,
        build_prompt_messages,
        extend_custom_prompt_messages,
    )
    from .instructions import (
        AUTO_COMMANDS_GUIDANCE,
        BROWSER_WORKFLOW_GUIDANCE,
        DEFAULT_SYSTEM_PROMPT,
        INSTRUCTION_BOUNDARY_SYSTEM_PROMPT,
        PLAN_MODE_SYSTEM_PROMPT,
        SCRIPT_AUTO_COMMANDS_GUIDANCE,
        USER_SHELL_MODE_GUIDANCE,
        WEB_SEARCH_GUIDANCE,
        WEB_SEARCH_UNAVAILABLE_GUIDANCE,
        scratch_folder_guidance,
    )
    from .parts import AssembledPrompt, PromptPart
    from .project_context import (
        DEFAULT_CONTEXT_FILE_MAX_CHARS,
        DEFAULT_CONTEXT_MAX_CHARS,
        MAX_PROJECT_FILES,
        PROJECT_CONTEXT_HEADER,
        build_project_context,
        build_untrusted_project_context,
    )

_LAZY_EXPORTS = {
    "AUTO_COMMANDS_GUIDANCE": ".instructions",
    "SCRIPT_AUTO_COMMANDS_GUIDANCE": ".instructions",
    "AssembledPrompt": ".parts",
    "BROWSER_WORKFLOW_GUIDANCE": ".instructions",
    "DEFAULT_CONTEXT_FILE_MAX_CHARS": ".project_context",
    "DEFAULT_CONTEXT_MAX_CHARS": ".project_context",
    "DEFAULT_SYSTEM_PROMPT": ".instructions",
    "DEFAULT_TOOL_GUIDANCE_MAX_CHARS": ".builder",
    "INSTRUCTION_BOUNDARY_SYSTEM_PROMPT": ".instructions",
    "MAX_PROJECT_FILES": ".project_context",
    "PLAN_MODE_SYSTEM_PROMPT": ".instructions",
    "PROJECT_CONTEXT_HEADER": ".project_context",
    "PromptPart": ".parts",
    "USER_SHELL_MODE_GUIDANCE": ".instructions",
    "WEB_SEARCH_GUIDANCE": ".instructions",
    "WEB_SEARCH_UNAVAILABLE_GUIDANCE": ".instructions",
    "assemble_custom_prompt": ".builder",
    "assemble_prompt": ".builder",
    "build_project_context": ".project_context",
    "build_prompt_messages": ".builder",
    "build_untrusted_project_context": ".project_context",
    "extend_custom_prompt_messages": ".builder",
    "scratch_folder_guidance": ".instructions",
}


def __getattr__(name: str) -> object:
    module_name = _LAZY_EXPORTS.get(name)
    if module_name is None:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    attribute = getattr(import_module(module_name, __name__), name)
    globals()[name] = attribute
    return attribute


def __dir__() -> list[str]:
    return sorted(__all__)


__all__ = [
    "DEFAULT_TOOL_GUIDANCE_MAX_CHARS",
    "AssembledPrompt",
    "PromptPart",
    "assemble_custom_prompt",
    "assemble_prompt",
    "build_prompt_messages",
    "extend_custom_prompt_messages",
    "DEFAULT_SYSTEM_PROMPT",
    "AUTO_COMMANDS_GUIDANCE",
    "SCRIPT_AUTO_COMMANDS_GUIDANCE",
    "BROWSER_WORKFLOW_GUIDANCE",
    "INSTRUCTION_BOUNDARY_SYSTEM_PROMPT",
    "PLAN_MODE_SYSTEM_PROMPT",
    "USER_SHELL_MODE_GUIDANCE",
    "WEB_SEARCH_GUIDANCE",
    "WEB_SEARCH_UNAVAILABLE_GUIDANCE",
    "scratch_folder_guidance",
    "DEFAULT_CONTEXT_FILE_MAX_CHARS",
    "DEFAULT_CONTEXT_MAX_CHARS",
    "GIT_CONTEXT_TIMEOUT_SECONDS",
    "MAX_GIT_STATUS_LINES",
    "MAX_PROJECT_FILES",
    "PROJECT_CONTEXT_HEADER",
    "PROJECT_CONTEXT_FILE_CANDIDATES",
    "PROJECT_FILE_CANDIDATES",
    "build_project_context",
    "build_untrusted_project_context",
    "find_project_context_root",
    "read_current_branch",
    "read_repository_status",
    "resolve_project_context_root",
]
