"""Trust-aware Agent Skills discovery and progressive loading."""

from importlib import import_module
from typing import TYPE_CHECKING

from wisp.skills.models import (
    PluginCommandEntry,
    SkillCatalog,
    SkillDiagnostic,
    SkillEntry,
    SkillInvocationEvidence,
    SkillSource,
)

# Session entries need the records above without loading discovery or tool execution.
if TYPE_CHECKING:
    from wisp.skills.discovery import discover_skills
    from wisp.skills.invocation import (
        ParsedPluginCommandInvocation,
        ParsedSkillInvocation,
        expand_plugin_command_invocation,
        expand_skill_invocation,
        parse_plugin_command_invocation,
        parse_skill_invocation,
    )
    from wisp.skills.loading import SkillResource, load_plugin_command_body, load_skill_resource
    from wisp.skills.tool import SkillTool

_LAZY_EXPORTS = {
    "ParsedPluginCommandInvocation": "wisp.skills.invocation",
    "ParsedSkillInvocation": "wisp.skills.invocation",
    "SkillResource": "wisp.skills.loading",
    "SkillTool": "wisp.skills.tool",
    "discover_skills": "wisp.skills.discovery",
    "expand_plugin_command_invocation": "wisp.skills.invocation",
    "expand_skill_invocation": "wisp.skills.invocation",
    "load_plugin_command_body": "wisp.skills.loading",
    "load_skill_resource": "wisp.skills.loading",
    "parse_plugin_command_invocation": "wisp.skills.invocation",
    "parse_skill_invocation": "wisp.skills.invocation",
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
    "ParsedPluginCommandInvocation",
    "ParsedSkillInvocation",
    "PluginCommandEntry",
    "SkillCatalog",
    "SkillDiagnostic",
    "SkillEntry",
    "SkillInvocationEvidence",
    "SkillResource",
    "SkillSource",
    "SkillTool",
    "discover_skills",
    "expand_plugin_command_invocation",
    "expand_skill_invocation",
    "load_plugin_command_body",
    "load_skill_resource",
    "parse_plugin_command_invocation",
    "parse_skill_invocation",
]
