"""Built-in command descriptors shared by Wisp frontends and runtime setup."""

from __future__ import annotations

from wisp.runtime.commands import CommandArgument, CommandCategory, CommandDescriptor


def builtin_command_descriptors() -> tuple[CommandDescriptor, ...]:
    """Return Wisp's built-in command descriptors in display order."""

    return (
        CommandDescriptor(
            name="help",
            title="Help",
            description="Show available commands",
            category=CommandCategory.general,
            order=10,
        ),
        CommandDescriptor(
            name="init",
            title="Initialize project",
            description="Inspect the project and create AGENTS.md",
            category=CommandCategory.general,
            order=15,
        ),
        CommandDescriptor(
            name="queue",
            title="Queues",
            description="Inspect and manage steering and follow-up queues",
            category=CommandCategory.session,
            order=18,
        ),
        CommandDescriptor(
            name="compact",
            title="Compact",
            description="Compact the session context",
            category=CommandCategory.session,
            arguments=(
                CommandArgument(
                    name="instructions",
                    description="Optional compaction guidance",
                ),
            ),
            accepts_arguments=True,
            order=20,
        ),
        CommandDescriptor(
            name="search",
            title="Web search",
            description="Show or toggle provider-native web search for this session",
            category=CommandCategory.configuration,
            arguments=(CommandArgument(name="state", description="Optional on or off"),),
            accepts_arguments=True,
            order=23,
        ),
        CommandDescriptor(
            name="context",
            title="Context",
            description="Show context and automatic-compaction status",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument(
                    name="auto",
                    description="Optional 'on' or 'off' automatic-compaction toggle",
                ),
                CommandArgument(
                    name="state",
                    description="Automatic-compaction state",
                ),
            ),
            accepts_arguments=True,
            order=22,
        ),
        CommandDescriptor(
            name="history",
            title="Prompt history",
            description="Search prompts submitted in this run",
            category=CommandCategory.general,
            order=25,
        ),
        CommandDescriptor(
            name="update",
            title="Update",
            description="Show instructions for checking or installing Wisp updates",
            category=CommandCategory.general,
            arguments=(
                CommandArgument(
                    name="action",
                    description="Optional 'check' or 'install' action",
                ),
            ),
            accepts_arguments=True,
            order=26,
        ),
        CommandDescriptor(
            name="skills",
            title="Agent Skills",
            description="Show loaded skills and discovery diagnostics",
            category=CommandCategory.general,
            order=27,
        ),
        CommandDescriptor(
            name="mcp",
            title="MCP servers",
            description="Show and manage MCP servers",
            category=CommandCategory.configuration,
            order=28,
        ),
        CommandDescriptor(
            name="plugin",
            title="Plugins",
            description="Manage plugin marketplaces and installed plugins",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument(
                    name="action",
                    description=(
                        "Optional list, install, uninstall, enable, disable, update, or marketplace"
                    ),
                ),
            ),
            accepts_arguments=True,
            order=28,
        ),
        CommandDescriptor(
            name="reload",
            title="Reload settings",
            description="Reload supported settings files while idle; report restart-only changes",
            category=CommandCategory.configuration,
            order=28,
        ),
        CommandDescriptor(
            name="permissions",
            title="Permissions",
            description="View or save this project's permission mode",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument(
                    "mode",
                    "Optional 'ask', 'auto' (edits), 'auto-commands' (macOS sandbox), or 'yolo'",
                ),
            ),
            accepts_arguments=True,
            order=28,
        ),
        CommandDescriptor(
            name="codemode",
            title="Codemode",
            description="View or save codemode availability and tool presentation",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument(
                    "setting",
                    "Optional 'automatic', 'always', 'never', or "
                    "'presentation direct_and_codemode|codemode_only'",
                ),
            ),
            accepts_arguments=True,
            order=28,
        ),
        CommandDescriptor(
            name="subagents",
            title="Subagents",
            description="View or save whether runs may hand tasks to subagents",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument("setting", "Optional 'on', 'off', or 'model <name>' ('-' clears)"),
            ),
            accepts_arguments=True,
            order=28,
        ),
        CommandDescriptor(
            name="plan",
            title="Plan mode",
            description="Switch to read-only planning mode",
            category=CommandCategory.configuration,
            order=28,
        ),
        CommandDescriptor(
            name="build",
            title="Build mode",
            description="Switch to normal build mode",
            category=CommandCategory.configuration,
            order=29,
        ),
        CommandDescriptor(
            name="model",
            title="Model",
            description="Show or switch the active model",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument(
                    name="model",
                    description="Optional model id",
                ),
                CommandArgument(
                    name="effort",
                    description="Optional effort tier or '-' to clear",
                ),
            ),
            accepts_arguments=True,
            order=30,
        ),
        CommandDescriptor(
            name="new",
            title="New session",
            description="Start a fresh session",
            category=CommandCategory.session,
            order=35,
        ),
        CommandDescriptor(
            name="resume",
            title="Resume",
            description="Browse or resume a previous session",
            category=CommandCategory.session,
            arguments=(
                CommandArgument(
                    name="session-id",
                    description="Optional session id, path, or prefix",
                ),
            ),
            accepts_arguments=True,
            order=40,
        ),
        CommandDescriptor(
            name="name",
            title="Name session",
            description="Set or clear the current session's display name",
            category=CommandCategory.session,
            arguments=(CommandArgument("display-name", "Display name or --clear", required=True),),
            accepts_arguments=True,
            order=41,
        ),
        CommandDescriptor(
            name="past-sessions",
            title="Share a past session",
            description="Choose a saved session to share with the next prompt",
            category=CommandCategory.session,
            arguments=(CommandArgument("action", "Optional 'clear' to remove the attachment"),),
            accepts_arguments=True,
            order=41,
        ),
        CommandDescriptor(
            name="clone",
            title="Clone session",
            description="Clone the current session",
            category=CommandCategory.session,
            order=42,
        ),
        CommandDescriptor(
            name="tree",
            title="Session tree",
            description="Browse the current session tree",
            category=CommandCategory.session,
            order=43,
        ),
        CommandDescriptor(
            name="unrevert",
            title="Restore session branch",
            description="Restore the previous session branch after navigation",
            category=CommandCategory.session,
            order=44,
        ),
        CommandDescriptor(
            name="cd",
            title="Change directory",
            description="Work from another folder, entering its project if it is outside this one",
            category=CommandCategory.session,
            arguments=(CommandArgument("path", "Folder: absolute, relative, or ~", required=True),),
            accepts_arguments=True,
            order=45,
        ),
        CommandDescriptor(
            name="ps",
            title="Background processes",
            description="Show the background processes the agent started that are still running",
            category=CommandCategory.session,
            order=46,
        ),
        CommandDescriptor(
            name="kill",
            title="Stop background process",
            description="Stop a background process the agent started, by /ps number or id",
            category=CommandCategory.session,
            arguments=(
                CommandArgument("process", "Number from /ps, or process id", required=True),
            ),
            accepts_arguments=True,
            order=47,
        ),
        CommandDescriptor(
            name="diff",
            title="Git diff",
            description="Review working tree changes against HEAD",
            category=CommandCategory.general,
            order=48,
        ),
        CommandDescriptor(
            name="provider",
            title="Provider",
            description="Show or switch the active provider",
            category=CommandCategory.configuration,
            arguments=(
                CommandArgument(
                    name="provider",
                    description="Optional provider name",
                ),
            ),
            accepts_arguments=True,
            order=50,
        ),
        CommandDescriptor(
            name="auth",
            title="Auth",
            description="Show credential status",
            category=CommandCategory.auth,
            arguments=(
                CommandArgument(
                    name="provider",
                    description="Optional provider name",
                ),
            ),
            accepts_arguments=True,
            order=60,
        ),
        CommandDescriptor(
            name="connect",
            title="Connect",
            description="Connect a model provider",
            category=CommandCategory.auth,
            arguments=(
                CommandArgument(
                    name="provider",
                    description="Optional provider name",
                ),
            ),
            accepts_arguments=True,
            order=70,
        ),
        CommandDescriptor(
            name="disconnect",
            title="Disconnect",
            description="Remove stored credentials",
            category=CommandCategory.auth,
            arguments=(
                CommandArgument(
                    name="provider",
                    description="Optional provider name",
                ),
            ),
            accepts_arguments=True,
            aliases=("logout",),
            order=80,
        ),
        CommandDescriptor(
            name="quit",
            title="Quit",
            description="Quit Wisp",
            category=CommandCategory.general,
            aliases=("exit", ":q"),
            order=90,
        ),
    )
