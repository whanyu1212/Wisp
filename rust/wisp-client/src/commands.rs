//! Frontend-neutral slash-command parsing, catalog merging, and completion state.

use crate::directory_completion::{self, DirectoryListing};
use crate::model_picker::{self, ModelCommand};
use std::borrow::Cow;
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use wisp_protocol::commands::{AgentMode, CodemodePresentation, CodemodeSetting, PermissionMode};
use wisp_protocol::events::{
    CommandDescriptor, PluginCommandEntry, SkillCatalogEntry, SkillCatalogSnapshot,
    is_valid_plugin_command_name,
};

pub const MAX_SHELL_COMMAND_CHARS: usize = 32_768;

/// Frontend-owned slash command registered locally with shared catalog merging.
#[derive(Clone, Copy, Debug)]
pub struct LocalCommandSpec<'a> {
    pub descriptor: &'a CommandDescriptor,
    pub usage: &'static str,
    pub replace_backend: bool,
}

/// Classification result separating shared commands from frontend-local commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClassifiedCommand {
    Shared(SharedCommand),
    Local {
        name: String,
        tail: String,
        usage: &'static str,
    },
}

/// Subcommands supported by `/plugin`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginCommand {
    Open,
    List {
        enabled_only: bool,
    },
    MarketplaceList,
    MarketplaceAdd {
        source: String,
        name: Option<String>,
        git_ref: Option<String>,
    },
    MarketplaceRemove {
        name: String,
        force: bool,
    },
    MarketplaceUpdate {
        name: Option<String>,
    },
    Install {
        spec: String,
    },
    Uninstall {
        spec: String,
        purge_data: bool,
    },
    SetEnabled {
        spec: String,
        enabled: bool,
    },
    Update {
        spec: Option<String>,
    },
    McpApprove {
        spec: String,
        server_name: Option<String>,
    },
    McpRevoke {
        spec: String,
        server_name: String,
    },
}

/// Frontend-neutral command recognized from composer input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SharedCommand {
    Help,
    Reload,
    Init,
    History,
    UpdateGuidance,
    Mode(AgentMode),
    Context,
    Diff,
    Queue,
    Skills,
    Plugin(PluginCommand),
    Mcp,
    Permissions(Option<PermissionMode>),
    Codemode(Option<CodemodeSetting>),
    CodemodePresentation(CodemodePresentation),
    /// Show the subagents setting, or turn subagents on or off.
    Subagents(Option<bool>),
    /// Choose the model fresh subagents use; `None` clears the choice.
    SubagentModel(Option<String>),
    AutoCompaction(bool),
    Search(Option<bool>),
    Compact(Option<String>),
    /// `/cd`: the folder to work from, as typed.
    ChangeDirectory(String),
    /// `/ps`: focus the running background processes.
    Processes,
    /// `/kill`: the process to stop, by `/ps` number or id.
    KillProcess(String),
    /// `!<command>`: run one local shell command outside model history.
    Shell(String),
    Quit,
    Model(ModelCommand),
    Session(SessionCommand),
    Invalid(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionCommand {
    Prompt,
    ResumeCatalog,
    SharePastSession,
    ClearSharedSession,
    ResumeSession(String),
    New,
    Name(String),
    Clone,
    Tree,
    Unrevert,
    Connect,
    Auth,
    Disconnect(Option<String>),
    Invalid(&'static str),
}

/// Shared Rust command syntax; descriptions and display order come from discovery.
pub fn usage(name: &str) -> Option<&'static str> {
    Some(match name {
        "help" => "/help",
        "reload" => "/reload",
        "init" => "/init",
        "history" => "/history",
        "update" => "/update [check|install]",
        "plan" => "/plan",
        "build" => "/build",
        "context" => "/context [auto on|off]",
        "diff" => "/diff",
        "search" => "/search [on|off]",
        "queue" => "/queue",
        "skills" => "/skills",
        "plugin" => "/plugin [list|install|uninstall|enable|disable|update|mcp|marketplace ...]",
        "mcp" => "/mcp",
        "permissions" => "/permissions [ask|auto|auto-commands|yolo]",
        "codemode" => {
            "/codemode [automatic|always|never|presentation direct_and_codemode|codemode_only]"
        }
        "subagents" => "/subagents [on|off|model <name>|model -]",
        "compact" => "/compact [instructions]",
        "quit" => "/quit",
        "model" => "/model [provider::model] [effort|-]",
        "provider" => "/provider [name]",
        "auth" => "/auth",
        "connect" => "/connect",
        "disconnect" => "/disconnect [provider]",
        "resume" => "/resume [session-id]",
        "past-sessions" => "/past-sessions [clear]",
        "new" => "/new",
        "name" => "/name <display name> | /name --clear",
        "clone" => "/clone",
        "tree" => "/tree",
        "unrevert" => "/unrevert",
        "cd" => "/cd <path>",
        "ps" => "/ps",
        "kill" => "/kill <number|process-id>",
        _ => return None,
    })
}

pub fn usage_with_locals(name: &str, locals: &[LocalCommandSpec<'_>]) -> Option<&'static str> {
    usage(name).or_else(|| {
        locals
            .iter()
            .find(|local| local.descriptor.name == name)
            .map(|local| local.usage)
    })
}

pub fn diff_command() -> &'static CommandDescriptor {
    static COMMAND: OnceLock<CommandDescriptor> = OnceLock::new();
    COMMAND.get_or_init(|| CommandDescriptor {
        name: "diff".into(),
        description: "Review working tree changes against HEAD".into(),
        slash_command: "/diff".into(),
        slash_aliases: Vec::new(),
        order: 48,
    })
}

/// Backend discovery keeps runtime commands authoritative; local and fallback
/// descriptors remain available when backend discovery omits them (or when
/// explicitly marked `replace_backend`).
pub fn merge_command_descriptors<'a>(
    catalog: Option<&'a [CommandDescriptor]>,
    locals: &[LocalCommandSpec<'a>],
) -> Vec<&'a CommandDescriptor> {
    let mut commands: Vec<_> = catalog.unwrap_or_default().iter().collect();
    for local in locals {
        if local.replace_backend {
            commands.retain(|command| command.name != local.descriptor.name);
        } else if commands
            .iter()
            .any(|command| command.name == local.descriptor.name)
        {
            continue;
        }
        let position = commands
            .iter()
            .position(|command| command.order > local.descriptor.order)
            .unwrap_or(commands.len());
        commands.insert(position, local.descriptor);
    }
    if !commands.iter().any(|command| command.name == "diff") {
        commands.push(diff_command());
    }
    commands
}

pub fn classify(text: &str, catalog: Option<&[CommandDescriptor]>) -> Option<SharedCommand> {
    match classify_with_locals(text, catalog, &[], "this frontend")? {
        ClassifiedCommand::Shared(command) => Some(command),
        ClassifiedCommand::Local { .. } => None,
    }
}

pub fn classify_with_locals(
    text: &str,
    catalog: Option<&[CommandDescriptor]>,
    locals: &[LocalCommandSpec<'_>],
    frontend_label: &str,
) -> Option<ClassifiedCommand> {
    if text.contains(['\n', '\r']) {
        return None;
    }
    let trimmed = text.trim();
    if let Some(shell) = trimmed.strip_prefix('!') {
        let command = shell.trim();
        return Some(ClassifiedCommand::Shared(if command.is_empty() {
            SharedCommand::Invalid("Usage: !<command> (for example, !git status)".into())
        } else if command.chars().count() > MAX_SHELL_COMMAND_CHARS {
            SharedCommand::Invalid(format!(
                "Shell commands may not exceed {MAX_SHELL_COMMAND_CHARS} characters."
            ))
        } else {
            SharedCommand::Shell(command.to_owned())
        }));
    }
    let token = trimmed.split_whitespace().next()?;
    if token.starts_with("/skill:") || is_plugin_command_token(token) {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    let canonical = match canonical_name(trimmed, token, &lower, catalog, locals) {
        ControlFlow::Continue(canonical) => canonical,
        ControlFlow::Break(command) => return command,
    };
    let Some(syntax) = usage_with_locals(canonical, locals) else {
        return Some(ClassifiedCommand::Shared(SharedCommand::Invalid(format!(
            "{token} is not available in {frontend_label} yet."
        ))));
    };
    let tail = &trimmed[token.len()..];
    if usage(canonical).is_none() {
        return Some(ClassifiedCommand::Local {
            name: canonical.to_owned(),
            tail: tail.to_owned(),
            usage: syntax,
        });
    }
    Some(ClassifiedCommand::Shared(parse_command(
        canonical, tail, syntax,
    )))
}

/// Resolves the first token to a command name, through Wisp's own names first
/// and then the backend catalog's slash commands and aliases. Breaks with what
/// `classify_with_locals` returns for a token that names no command it can run.
fn canonical_name<'a>(
    trimmed: &str,
    token: &str,
    lower: &'a str,
    catalog: Option<&'a [CommandDescriptor]>,
    locals: &[LocalCommandSpec<'a>],
) -> ControlFlow<Option<ClassifiedCommand>, &'a str> {
    let name = lower.strip_prefix('/').unwrap_or(lower);
    if matches!(lower, "/exit" | ":q") {
        return ControlFlow::Continue("quit");
    }
    if lower == "/logout" {
        return ControlFlow::Continue("disconnect");
    }
    if lower.starts_with('/') && usage_with_locals(name, locals).is_some() && name != "init" {
        return ControlFlow::Continue(name);
    }
    if let Some(descriptor) =
        merge_command_descriptors(catalog, locals)
            .into_iter()
            .find(|descriptor| {
                descriptor.slash_command.eq_ignore_ascii_case(token)
                    || descriptor
                        .slash_aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(token))
            })
    {
        return ControlFlow::Continue(&descriptor.name);
    }
    if lower.starts_with('/') && name == "init" {
        let message = if trimmed[token.len()..].trim().is_empty() {
            "/init is not available from this backend."
        } else {
            "Usage: /init"
        };
        return ControlFlow::Break(Some(ClassifiedCommand::Shared(SharedCommand::Invalid(
            message.into(),
        ))));
    }
    let bare_word = trimmed == token
        && lower.starts_with('/')
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphabetic() || c == '-');
    ControlFlow::Break(bare_word.then(|| {
        ClassifiedCommand::Shared(SharedCommand::Invalid(format!(
            "Unknown command: {token}. Use /help."
        )))
    }))
}

/// Parses a known shared command's arguments. `tail` is the text after the
/// command token and `syntax` its usage line.
fn parse_command(canonical: &str, tail: &str, syntax: &str) -> SharedCommand {
    match canonical {
        "diff" | "help" | "init" | "history" | "plan" | "build" | "quit" | "skills" | "mcp"
        | "queue" | "ps" | "reload"
            if !tail.trim().is_empty() =>
        {
            SharedCommand::Invalid(format!("Usage: {syntax}"))
        }
        "diff" => SharedCommand::Diff,
        "help" => SharedCommand::Help,
        "reload" => SharedCommand::Reload,
        "init" => SharedCommand::Init,
        "history" => SharedCommand::History,
        "queue" => SharedCommand::Queue,
        "update" => parse_update(tail),
        "search" => parse_search(tail, syntax),
        "skills" => SharedCommand::Skills,
        "plugin" => parse_plugin(tail, syntax),
        "mcp" => SharedCommand::Mcp,
        "permissions" => parse_permissions(tail, syntax),
        "codemode" => parse_codemode(tail, syntax),
        "subagents" => parse_subagents(tail, syntax),
        "plan" => SharedCommand::Mode(AgentMode::Plan),
        "build" => SharedCommand::Mode(AgentMode::Build),
        "context" => parse_context(tail, syntax),
        "compact" => {
            SharedCommand::Compact((!tail.trim().is_empty()).then(|| tail.trim().to_owned()))
        }
        // The whole tail is the path, spaces included; the backend resolves it.
        "cd" if tail.trim().is_empty() => SharedCommand::Invalid(format!("Usage: {syntax}")),
        "cd" => SharedCommand::ChangeDirectory(tail.trim().to_owned()),
        "ps" => SharedCommand::Processes,
        "kill" if tail.split_whitespace().count() != 1 => {
            SharedCommand::Invalid(format!("Usage: {syntax}"))
        }
        "kill" => SharedCommand::KillProcess(tail.trim().to_owned()),
        "quit" => SharedCommand::Quit,
        "model" | "provider" => SharedCommand::Model(
            model_picker::command(&format!("/{canonical}{tail}")).expect("known model command"),
        ),
        _ => SharedCommand::Session(session_command(&format!("/{canonical}{tail}"))),
    }
}

fn parse_update(tail: &str) -> SharedCommand {
    match tail.trim() {
        "" | "check" | "install" => SharedCommand::UpdateGuidance,
        _ => SharedCommand::Invalid("Usage: /update [check|install]".into()),
    }
}

fn parse_search(tail: &str, syntax: &str) -> SharedCommand {
    match tail.trim() {
        "" => SharedCommand::Search(None),
        "on" => SharedCommand::Search(Some(true)),
        "off" => SharedCommand::Search(Some(false)),
        _ => SharedCommand::Invalid(format!("Usage: {syntax}")),
    }
}

fn parse_permissions(tail: &str, syntax: &str) -> SharedCommand {
    match tail.trim() {
        "" => SharedCommand::Permissions(None),
        "ask" => SharedCommand::Permissions(Some(PermissionMode::Ask)),
        "auto" => SharedCommand::Permissions(Some(PermissionMode::Auto)),
        "auto-commands" => SharedCommand::Permissions(Some(PermissionMode::AutoCommands)),
        "yolo" => SharedCommand::Permissions(Some(PermissionMode::Yolo)),
        _ => SharedCommand::Invalid(format!("Usage: {syntax}")),
    }
}

fn parse_codemode(tail: &str, syntax: &str) -> SharedCommand {
    match tail.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => SharedCommand::Codemode(None),
        ["automatic"] => SharedCommand::Codemode(Some(CodemodeSetting::Automatic)),
        ["always"] => SharedCommand::Codemode(Some(CodemodeSetting::Always)),
        ["never"] => SharedCommand::Codemode(Some(CodemodeSetting::Never)),
        ["presentation", "direct_and_codemode"] => {
            SharedCommand::CodemodePresentation(CodemodePresentation::DirectAndCodemode)
        }
        ["presentation", "codemode_only"] => {
            SharedCommand::CodemodePresentation(CodemodePresentation::CodemodeOnly)
        }
        _ => SharedCommand::Invalid(format!("Usage: {syntax}")),
    }
}

fn parse_subagents(tail: &str, syntax: &str) -> SharedCommand {
    match tail.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => SharedCommand::Subagents(None),
        ["on"] => SharedCommand::Subagents(Some(true)),
        ["off"] => SharedCommand::Subagents(Some(false)),
        // As with `/model`, a dash clears the choice.
        ["model", "-"] => SharedCommand::SubagentModel(None),
        ["model", name] => SharedCommand::SubagentModel(Some((*name).to_owned())),
        _ => SharedCommand::Invalid(format!("Usage: {syntax}")),
    }
}

fn parse_context(tail: &str, syntax: &str) -> SharedCommand {
    match tail.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => SharedCommand::Context,
        ["auto", "on"] => SharedCommand::AutoCompaction(true),
        ["auto", "off"] => SharedCommand::AutoCompaction(false),
        _ => SharedCommand::Invalid(format!("Usage: {syntax}")),
    }
}

/// Returns whether `token` is a `/<plugin>:<command>` prompt directive forwarded to Python.
pub fn is_plugin_command_token(token: &str) -> bool {
    token
        .strip_prefix('/')
        .is_some_and(is_valid_plugin_command_name)
}

fn split_shell_tokens(input: &str) -> Result<Vec<String>, ()> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if q == '"' && ch == '\\' {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    } else {
                        return Err(());
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch == '\\' {
                    in_token = true;
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    } else {
                        return Err(());
                    }
                } else {
                    in_token = true;
                    current.push(ch);
                }
            }
        }
    }
    if quote.is_some() {
        return Err(());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn take_opt_value(tokens: &[String], index: &mut usize, flag: &str) -> Result<Option<String>, ()> {
    let token = &tokens[*index];
    if token == flag {
        *index += 1;
        let value = tokens.get(*index).ok_or(())?;
        if value.is_empty() {
            return Err(());
        }
        *index += 1;
        Ok(Some(value.clone()))
    } else if let Some(rest) = token.strip_prefix(&format!("{flag}=")) {
        if rest.is_empty() {
            return Err(());
        }
        *index += 1;
        Ok(Some(rest.to_owned()))
    } else {
        Ok(None)
    }
}

fn parse_marketplace_add(args: &[String]) -> Result<PluginCommand, &'static str> {
    const USAGE: &str = "Usage: /plugin marketplace add <source> [--name <name>] [--ref <ref>]";
    let mut source: Option<String> = None;
    let mut name: Option<String> = None;
    let mut git_ref: Option<String> = None;
    let mut idx = 0;
    while idx < args.len() {
        if let Some(val) = take_opt_value(args, &mut idx, "--name").map_err(|()| USAGE)? {
            if name.is_some() {
                return Err(USAGE);
            }
            name = Some(val);
            continue;
        }
        if let Some(val) = take_opt_value(args, &mut idx, "--ref").map_err(|()| USAGE)? {
            if git_ref.is_some() {
                return Err(USAGE);
            }
            git_ref = Some(val);
            continue;
        }
        let token = &args[idx];
        if token.is_empty() || token.starts_with('-') || source.is_some() {
            return Err(USAGE);
        }
        source = Some(token.clone());
        idx += 1;
    }
    let Some(source) = source else {
        return Err(USAGE);
    };
    Ok(PluginCommand::MarketplaceAdd {
        source,
        name,
        git_ref,
    })
}

fn parse_marketplace_remove(args: &[String]) -> Result<PluginCommand, &'static str> {
    const USAGE: &str = "Usage: /plugin marketplace remove <name> [--force]";
    let mut name: Option<String> = None;
    let mut force = false;
    for token in args {
        if token == "--force" {
            if force {
                return Err(USAGE);
            }
            force = true;
        } else if token.is_empty() || token.starts_with('-') || name.is_some() {
            return Err(USAGE);
        } else {
            name = Some(token.clone());
        }
    }
    let Some(name) = name else {
        return Err(USAGE);
    };
    Ok(PluginCommand::MarketplaceRemove { name, force })
}

fn parse_uninstall(args: &[String]) -> Result<PluginCommand, &'static str> {
    const USAGE: &str = "Usage: /plugin uninstall <spec> [--purge-data]";
    let mut spec: Option<String> = None;
    let mut purge_data = false;
    for token in args {
        if token == "--purge-data" {
            if purge_data {
                return Err(USAGE);
            }
            purge_data = true;
        } else if token.is_empty() || token.starts_with('-') || spec.is_some() {
            return Err(USAGE);
        } else {
            spec = Some(token.clone());
        }
    }
    let Some(spec) = spec else {
        return Err(USAGE);
    };
    Ok(PluginCommand::Uninstall { spec, purge_data })
}

fn parse_plugin(tail: &str, syntax: &str) -> SharedCommand {
    let Ok(tokens) = split_shell_tokens(tail) else {
        return SharedCommand::Invalid("Unclosed quote in /plugin command.".into());
    };
    let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
    match refs.as_slice() {
        [] => SharedCommand::Plugin(PluginCommand::Open),
        ["list"] => SharedCommand::Plugin(PluginCommand::List {
            enabled_only: false,
        }),
        ["list", "--enabled-only"] => {
            SharedCommand::Plugin(PluginCommand::List { enabled_only: true })
        }
        ["marketplace"] | ["marketplace", "list"] => {
            SharedCommand::Plugin(PluginCommand::MarketplaceList)
        }
        ["marketplace", "add", ..] => match parse_marketplace_add(&tokens[2..]) {
            Ok(cmd) => SharedCommand::Plugin(cmd),
            Err(usage) => SharedCommand::Invalid(usage.into()),
        },
        ["marketplace", "remove", ..] => match parse_marketplace_remove(&tokens[2..]) {
            Ok(cmd) => SharedCommand::Plugin(cmd),
            Err(usage) => SharedCommand::Invalid(usage.into()),
        },
        ["marketplace", "update"] => {
            SharedCommand::Plugin(PluginCommand::MarketplaceUpdate { name: None })
        }
        ["marketplace", "update", name] if !name.is_empty() && !name.starts_with('-') => {
            SharedCommand::Plugin(PluginCommand::MarketplaceUpdate {
                name: Some((*name).to_owned()),
            })
        }
        ["install", spec] if !spec.is_empty() && !spec.starts_with('-') => {
            SharedCommand::Plugin(PluginCommand::Install {
                spec: (*spec).to_owned(),
            })
        }
        ["uninstall", ..] => match parse_uninstall(&tokens[1..]) {
            Ok(cmd) => SharedCommand::Plugin(cmd),
            Err(usage) => SharedCommand::Invalid(usage.into()),
        },
        ["enable", spec] if !spec.is_empty() && !spec.starts_with('-') => {
            SharedCommand::Plugin(PluginCommand::SetEnabled {
                spec: (*spec).to_owned(),
                enabled: true,
            })
        }
        ["disable", spec] if !spec.is_empty() && !spec.starts_with('-') => {
            SharedCommand::Plugin(PluginCommand::SetEnabled {
                spec: (*spec).to_owned(),
                enabled: false,
            })
        }
        ["update"] => SharedCommand::Plugin(PluginCommand::Update { spec: None }),
        ["update", spec] if !spec.is_empty() && !spec.starts_with('-') => {
            SharedCommand::Plugin(PluginCommand::Update {
                spec: Some((*spec).to_owned()),
            })
        }
        ["mcp", "approve", spec] if !spec.is_empty() && !spec.starts_with('-') => {
            SharedCommand::Plugin(PluginCommand::McpApprove {
                spec: (*spec).to_owned(),
                server_name: None,
            })
        }
        ["mcp", "approve", spec, server_name]
            if !spec.is_empty()
                && !spec.starts_with('-')
                && !server_name.is_empty()
                && !server_name.starts_with('-') =>
        {
            SharedCommand::Plugin(PluginCommand::McpApprove {
                spec: (*spec).to_owned(),
                server_name: Some((*server_name).to_owned()),
            })
        }
        ["mcp", "approve", ..] => {
            SharedCommand::Invalid("Usage: /plugin mcp approve <spec> [server]".into())
        }
        ["mcp", "revoke", spec, server_name]
            if !spec.is_empty()
                && !spec.starts_with('-')
                && !server_name.is_empty()
                && !server_name.starts_with('-') =>
        {
            SharedCommand::Plugin(PluginCommand::McpRevoke {
                spec: (*spec).to_owned(),
                server_name: (*server_name).to_owned(),
            })
        }
        ["mcp", "revoke", ..] => {
            SharedCommand::Invalid("Usage: /plugin mcp revoke <spec> <server>".into())
        }
        _ => SharedCommand::Invalid(format!("Usage: {syntax}")),
    }
}

pub fn session_command(prompt: &str) -> SessionCommand {
    let trimmed = prompt.trim();
    if trimmed == "/resume" {
        return SessionCommand::ResumeCatalog;
    }
    if trimmed == "/new" {
        return SessionCommand::New;
    }
    if trimmed == "/clone" {
        return SessionCommand::Clone;
    }
    if trimmed == "/tree" {
        return SessionCommand::Tree;
    }
    if trimmed == "/unrevert" {
        return SessionCommand::Unrevert;
    }
    if trimmed == "/connect" {
        return SessionCommand::Connect;
    }
    if trimmed == "/auth" {
        return SessionCommand::Auth;
    }
    if matches!(trimmed, "/disconnect" | "/logout") {
        return SessionCommand::Disconnect(None);
    }
    let parts = trimmed.split_whitespace().collect::<Vec<_>>();
    match parts.as_slice() {
        ["/past-sessions"] => SessionCommand::SharePastSession,
        ["/past-sessions", "clear"] => SessionCommand::ClearSharedSession,
        ["/past-sessions", ..] => SessionCommand::Invalid("Usage: /past-sessions [clear]"),
        ["/resume", session_id] => SessionCommand::ResumeSession((*session_id).into()),
        ["/resume", ..] => SessionCommand::Invalid("Usage: /resume [session-id]"),
        ["/new", ..] => SessionCommand::Invalid("Usage: /new"),
        ["/clone", ..] => SessionCommand::Invalid("Usage: /clone"),
        ["/tree", ..] => SessionCommand::Invalid("Usage: /tree"),
        ["/unrevert", ..] => SessionCommand::Invalid("Usage: /unrevert"),
        ["/connect", ..] => SessionCommand::Invalid("Usage: /connect"),
        ["/auth", ..] => SessionCommand::Invalid("Usage: /auth"),
        ["/disconnect" | "/logout", provider] => {
            SessionCommand::Disconnect(Some((*provider).into()))
        }
        ["/disconnect" | "/logout", ..] => SessionCommand::Invalid("Usage: /disconnect [provider]"),
        ["/name", "--clear"] => SessionCommand::Name(String::new()),
        ["/name", "--clear", ..] | ["/name"] => {
            SessionCommand::Invalid("Usage: /name <display name> | /name --clear")
        }
        ["/name", ..] => SessionCommand::Name(
            trimmed
                .strip_prefix("/name")
                .expect("matched /name command")
                .trim()
                .into(),
        ),
        _ => SessionCommand::Prompt,
    }
}

pub fn is_supported_token(token: &str, catalog: Option<&[CommandDescriptor]>) -> bool {
    is_supported_token_with_locals(token, catalog, &[])
}

pub fn is_supported_token_with_locals(
    token: &str,
    catalog: Option<&[CommandDescriptor]>,
    locals: &[LocalCommandSpec<'_>],
) -> bool {
    merge_command_descriptors(catalog, locals)
        .into_iter()
        .any(|descriptor| {
            usage_with_locals(&descriptor.name, locals).is_some()
                && (descriptor.slash_command.eq_ignore_ascii_case(token)
                    || descriptor
                        .slash_aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(token)))
        })
}

/// What the composer's completion popup completes.
#[derive(Clone, Debug, Eq, PartialEq)]
enum CompletionContext {
    /// The command token under the cursor, and its text.
    Command(Range<usize>, String),
    /// The path typed after `/cd `, and its text.
    Directory(Range<usize>, String),
}

impl CompletionContext {
    fn range(&self) -> &Range<usize> {
        match self {
            Self::Command(range, _) | Self::Directory(range, _) => range,
        }
    }
}

/// The path after `/cd ` while the cursor sits at its end.
fn directory_context(
    text: &str,
    cursor_offset: usize,
    has_selection: bool,
) -> Option<(Range<usize>, String)> {
    if has_selection
        || cursor_offset > text.len()
        || !text.is_char_boundary(cursor_offset)
        || text.contains(['\n', '\r'])
        || cursor_offset != text.len()
    {
        return None;
    }
    let trimmed = text.trim_start();
    let token = trimmed.split_whitespace().next()?;
    let after = &trimmed[token.len()..];
    if !token.eq_ignore_ascii_case("/cd") || !after.starts_with(char::is_whitespace) {
        return None;
    }
    let start = text.len() - after.trim_start().len();
    Some((start..text.len(), text[start..].to_owned()))
}

fn token_context(
    text: &str,
    cursor_offset: usize,
    has_selection: bool,
) -> Option<(Range<usize>, String)> {
    if has_selection
        || cursor_offset > text.len()
        || !text.is_char_boundary(cursor_offset)
        || text.contains(['\n', '\r'])
    {
        return None;
    }
    let trimmed = text.trim_start();
    let start = text.len() - trimmed.len();
    let token = trimmed.split_whitespace().next()?;
    let end = start + token.len();
    if !token.starts_with('/') || !(start + 1..=end).contains(&cursor_offset) {
        return None;
    }
    Some((start..end, token.to_owned()))
}

#[derive(Default)]
pub struct Completion {
    context: Option<CompletionContext>,
    /// The folders that complete a `/cd` path, listed when its context or the
    /// working folder changes.
    directories: DirectoryListing,
    /// The working folder `directories` was listed from.
    listed_from: Option<String>,
    selected: usize,
    dismissed: bool,
    rendered: Option<String>,
}

pub struct CompletionView<'a> {
    pub items: Vec<CompletionItem<'a>>,
    pub selected: usize,
    pub query: &'a str,
}

#[derive(Clone, Copy)]
pub enum CompletionItem<'a> {
    Command(&'a CommandDescriptor),
    Skill(&'a SkillCatalogEntry),
    PluginCommand(&'a PluginCommandEntry),
    /// A folder for `/cd`, as the whole path it completes to.
    Directory(&'a str),
}

impl<'a> CompletionItem<'a> {
    pub fn spelling(self) -> Cow<'a, str> {
        match self {
            Self::Command(command) => Cow::Borrowed(&command.slash_command),
            Self::Skill(skill) => Cow::Owned(format!("/skill:{}", skill.name)),
            Self::PluginCommand(command) => Cow::Owned(format!("/{}", command.name)),
            Self::Directory(path) => Cow::Borrowed(path),
        }
    }

    pub fn description(self) -> String {
        match self {
            Self::Command(command) if command.name == "update" => {
                "Show external update instructions (no install or restart)".into()
            }
            Self::Command(command) => {
                crate::text_sanitize::sanitize_control_text(&command.description)
            }
            Self::Skill(skill) => format!(
                "[{}] {}",
                skill.source.as_str(),
                crate::text_sanitize::sanitize_control_text(&skill.description)
            ),
            Self::PluginCommand(command) => {
                let desc = crate::text_sanitize::sanitize_control_text(&command.description);
                let hint = command
                    .argument_hint
                    .as_deref()
                    .map(crate::text_sanitize::sanitize_control_text)
                    .filter(|value| !value.is_empty());
                match (desc.is_empty(), hint) {
                    (false, Some(hint)) => format!("[{}] {desc} ({hint})", command.source.as_str()),
                    (false, None) => format!("[{}] {desc}", command.source.as_str()),
                    (true, Some(hint)) => format!("[{}] ({hint})", command.source.as_str()),
                    (true, None) => format!("[{}]", command.source.as_str()),
                }
            }
            Self::Directory(_) => String::new(),
        }
    }

    pub fn takes_arguments(self, locals: &[LocalCommandSpec<'_>]) -> bool {
        match self {
            Self::Command(command) => {
                usage_with_locals(&command.name, locals).is_some_and(|u| u.contains(' '))
            }
            Self::Skill(_) | Self::PluginCommand(_) => true,
            // A folder ends in `/`, ready for the next name.
            Self::Directory(_) => false,
        }
    }
}

impl Completion {
    // The scheduler preserves this painted choice while draining a finite event prefix.
    pub fn rendered_selection(&self) -> Option<&str> {
        self.rendered.as_deref()
    }

    /// Follows the composer, listing folders again when a `/cd` path changes.
    /// `cwd` is where a relative path starts: the folder the backend reports.
    pub fn sync(
        &mut self,
        text: &str,
        cursor_offset: usize,
        has_selection: bool,
        cwd: Option<&str>,
    ) {
        let context = token_context(text, cursor_offset, has_selection)
            .map(|(range, token)| CompletionContext::Command(range, token))
            .or_else(|| {
                directory_context(text, cursor_offset, has_selection)
                    .map(|(range, partial)| CompletionContext::Directory(range, partial))
            });
        let directory = matches!(context, Some(CompletionContext::Directory(..)));
        // A folder reported after the path was typed lists it again, keeping the choice.
        if directory && self.context == context && self.listed_from.as_deref() != cwd {
            self.list_directories(cwd);
        }
        if self.context != context {
            self.context = context;
            if directory {
                self.list_directories(cwd);
            } else {
                self.directories = DirectoryListing::default();
            }
            self.selected = 0;
            self.dismissed = false;
            self.rendered = None;
        }
    }

    fn list_directories(&mut self, cwd: Option<&str>) {
        let Some(CompletionContext::Directory(_, partial)) = &self.context else {
            return;
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.directories = directory_completion::list(partial, cwd.map(Path::new), home.as_deref());
        self.listed_from = cwd.map(str::to_owned);
        self.rendered = None;
    }

    pub fn invalidate(&mut self) {
        self.rendered = None;
    }

    pub fn dismiss(&mut self) {
        self.dismissed = true;
        self.invalidate();
    }

    pub fn view<'a>(
        &'a self,
        catalog: Option<&'a [CommandDescriptor]>,
        skills: Option<&'a SkillCatalogSnapshot>,
    ) -> Option<CompletionView<'a>> {
        self.view_with_locals(catalog, skills, &[])
    }

    pub fn view_with_locals<'a>(
        &'a self,
        catalog: Option<&'a [CommandDescriptor]>,
        skills: Option<&'a SkillCatalogSnapshot>,
        locals: &[LocalCommandSpec<'a>],
    ) -> Option<CompletionView<'a>> {
        if self.dismissed {
            return None;
        }
        let (range, prefix) = match self.context.as_ref()? {
            CompletionContext::Command(range, prefix) => (range, prefix),
            CompletionContext::Directory(_, partial) => {
                let items: Vec<_> = self
                    .directories
                    .candidates
                    .iter()
                    .map(|path| CompletionItem::Directory(path))
                    .collect();
                if items.is_empty() {
                    return None;
                }
                let selected = self.selected.min(items.len() - 1);
                return Some(CompletionView {
                    items,
                    selected,
                    query: partial.as_str(),
                });
            }
        };
        let lower_prefix = prefix.to_ascii_lowercase();
        let items: Vec<_> = merge_command_descriptors(catalog, locals)
            .into_iter()
            .filter(|item| {
                usage_with_locals(&item.name, locals).is_some()
                    && item
                        .slash_command
                        .to_ascii_lowercase()
                        .starts_with(&lower_prefix)
            })
            .map(CompletionItem::Command)
            .chain(
                // Python recognizes skill directives only at byte zero.
                skills
                    .filter(|_| range.start == 0)
                    .into_iter()
                    .flat_map(|catalog| &catalog.entries)
                    .filter(|skill| {
                        skill.is_invocable()
                            && format!("/skill:{}", skill.name).starts_with(&lower_prefix)
                    })
                    .map(CompletionItem::Skill),
            )
            .chain(
                // Python recognizes plugin command directives only at byte zero.
                skills
                    .filter(|_| range.start == 0)
                    .into_iter()
                    .flat_map(|catalog| &catalog.commands)
                    .filter(|command| {
                        command.is_invocable()
                            && format!("/{}", command.name).starts_with(&lower_prefix)
                    })
                    .map(CompletionItem::PluginCommand),
            )
            .collect();
        if items.is_empty() {
            return None;
        }
        let selected = self.selected.min(items.len() - 1);
        Some(CompletionView {
            items,
            selected,
            query: prefix.as_str(),
        })
    }

    pub fn move_selection(&mut self, down: bool, count: usize) {
        if count == 0 {
            self.selected = 0;
            self.invalidate();
            return;
        }
        let current = self.selected.min(count - 1);
        self.selected = if down {
            (current + 1) % count
        } else {
            (current + count - 1) % count
        };
        self.invalidate();
    }

    pub fn select_mouse(&mut self, index: usize, count: usize) -> bool {
        if self.rendered.is_none() || index >= count {
            return false;
        }
        self.selected = index;
        self.invalidate();
        true
    }

    pub fn mark_rendered(&mut self, name: String) {
        self.rendered = Some(name);
    }

    /// A selection may fill text only after that exact choice has been displayed.
    pub fn replacement(
        &self,
        item: CompletionItem<'_>,
        text: &str,
    ) -> Option<(Range<usize>, String)> {
        self.replacement_with_locals(item, text, &[])
    }

    /// A selection may fill text only after that exact choice has been displayed.
    pub fn replacement_with_locals(
        &self,
        item: CompletionItem<'_>,
        text: &str,
        locals: &[LocalCommandSpec<'_>],
    ) -> Option<(Range<usize>, String)> {
        let spelling = item.spelling();
        if self.rendered.as_deref() != Some(spelling.as_ref()) {
            return None;
        }
        let range = self.context.as_ref()?.range();
        text.get(range.clone())?;
        let tail = text.get(range.end..)?;
        let mut replacement = spelling.into_owned();
        if tail.is_empty() && item.takes_arguments(locals) {
            replacement.push(' ');
        }
        Some((range.clone(), replacement))
    }

    /// Whether the typed text is already complete, so Enter submits it rather than
    /// taking the selection. For `/cd` that is a path naming a folder: Enter moves
    /// there, while Tab still descends into the selected subfolder.
    pub fn is_exact(&self, item: CompletionItem<'_>) -> bool {
        match (self.context.as_ref(), item) {
            (Some(CompletionContext::Command(_, token)), CompletionItem::Command(_)) => {
                token.eq_ignore_ascii_case(&item.spelling())
            }
            (
                Some(CompletionContext::Command(_, token)),
                CompletionItem::Skill(_) | CompletionItem::PluginCommand(_),
            ) => token == item.spelling().as_ref(),
            (Some(CompletionContext::Directory(..)), CompletionItem::Directory(_)) => {
                self.directories.names_directory
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<CommandDescriptor> {
        [
            "help",
            "init",
            "plan",
            "build",
            "model",
            "provider",
            "auth",
            "connect",
            "disconnect",
            "resume",
            "new",
            "name",
            "clone",
            "tree",
            "unrevert",
            "context",
            "compact",
            "skills",
            "mcp",
            "history",
            "update",
            "quit",
        ]
        .into_iter()
        .enumerate()
        .map(|(order, name)| CommandDescriptor {
            name: name.into(),
            description: format!("Describe {name}"),
            slash_command: format!("/{name}"),
            slash_aliases: match name {
                "quit" => vec!["/exit".into(), ":q".into()],
                "disconnect" => vec!["/logout".into()],
                _ => vec![],
            },
            order: order as i64,
        })
        .collect()
    }

    #[test]
    fn auth_and_disconnect_commands_close_catalog_drift() {
        let catalog = catalog();
        for input in ["/auth", " /AUTH "] {
            assert_eq!(
                classify(input, Some(&catalog)),
                Some(SharedCommand::Session(SessionCommand::Auth)),
                "{input}"
            );
            assert_eq!(
                classify(input, None),
                Some(SharedCommand::Session(SessionCommand::Auth)),
                "{input}"
            );
        }
        assert!(matches!(
            classify("/auth extra", Some(&catalog)),
            Some(SharedCommand::Session(SessionCommand::Invalid(
                "Usage: /auth"
            )))
        ));
        for input in ["/disconnect", "/logout"] {
            assert_eq!(
                classify(input, Some(&catalog)),
                Some(SharedCommand::Session(SessionCommand::Disconnect(None))),
                "{input}"
            );
            assert_eq!(
                classify(input, None),
                Some(SharedCommand::Session(SessionCommand::Disconnect(None))),
                "{input}"
            );
        }
        for input in ["/disconnect openai", "/logout openai"] {
            assert_eq!(
                classify(input, Some(&catalog)),
                Some(SharedCommand::Session(SessionCommand::Disconnect(Some(
                    "openai".into()
                )))),
                "{input}"
            );
            assert_eq!(
                classify(input, None),
                Some(SharedCommand::Session(SessionCommand::Disconnect(Some(
                    "openai".into()
                )))),
                "{input}"
            );
        }
        for bad in ["/disconnect a b", "/logout a b"] {
            assert_eq!(
                classify(bad, Some(&catalog)),
                Some(SharedCommand::Session(SessionCommand::Invalid(
                    "Usage: /disconnect [provider]"
                ))),
                "{bad}"
            );
        }
    }

    #[test]
    fn local_command_specs_override_or_defer_to_backend_catalog() {
        let mut catalog = catalog();
        let backend_theme = CommandDescriptor {
            name: "theme".into(),
            description: "Backend theme".into(),
            slash_command: "/theme".into(),
            slash_aliases: Vec::new(),
            order: 1,
        };
        let backend_logo = CommandDescriptor {
            name: "logo".into(),
            description: "Backend logo".into(),
            slash_command: "/logo".into(),
            slash_aliases: vec!["/mark".into()],
            order: 2,
        };
        catalog.push(backend_theme);
        catalog.push(backend_logo);

        let local_theme = CommandDescriptor {
            name: "theme".into(),
            description: "Local theme".into(),
            slash_command: "/theme".into(),
            slash_aliases: Vec::new(),
            order: 100,
        };
        let local_logo = CommandDescriptor {
            name: "logo".into(),
            description: "Local logo".into(),
            slash_command: "/logo".into(),
            slash_aliases: Vec::new(),
            order: 101,
        };
        let locals = [
            LocalCommandSpec {
                descriptor: &local_theme,
                usage: "/theme [name]",
                replace_backend: true,
            },
            LocalCommandSpec {
                descriptor: &local_logo,
                usage: "/logo [name]",
                replace_backend: false,
            },
        ];

        let merged = merge_command_descriptors(Some(&catalog), &locals);
        let themes: Vec<_> = merged.iter().filter(|d| d.name == "theme").collect();
        let logos: Vec<_> = merged.iter().filter(|d| d.name == "logo").collect();
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].description, "Local theme");
        assert_eq!(logos.len(), 1);
        assert_eq!(logos[0].description, "Backend logo");
        assert_eq!(
            classify_with_locals("/mark classic", Some(&catalog), &locals, "test"),
            Some(ClassifiedCommand::Local {
                name: "logo".into(),
                tail: " classic".into(),
                usage: "/logo [name]",
            })
        );
    }

    #[test]
    fn shared_classifier_and_completion_work_over_plain_text_and_cursor() {
        let catalog = catalog();
        assert_eq!(
            classify("!git status", None),
            Some(SharedCommand::Shell("git status".into()))
        );
        assert_eq!(
            classify("/cd ~/my work ", None),
            Some(SharedCommand::ChangeDirectory("~/my work".into()))
        );
        assert!(matches!(
            classify("/unknown", Some(&catalog)),
            Some(SharedCommand::Invalid(_))
        ));

        let mut completion = Completion::default();
        let text = "  /mo 候選";
        completion.sync(text, 5, false, None);
        let view = completion.view(Some(&catalog), None).unwrap();
        assert_eq!(view.items.len(), 1);
        let item = view.items[0];
        assert_eq!(item.spelling(), "/model");
        assert!(completion.replacement(item, text).is_none());
        completion.mark_rendered("/model".into());
        let item = completion.view(Some(&catalog), None).unwrap().items[0];
        assert_eq!(
            completion.replacement(item, text),
            Some((2..5, "/model".into()))
        );
        // Shortened or mid-codepoint replacement text returns None instead of panicking.
        assert!(completion.replacement(item, "/m").is_none());
        assert!(completion.replacement(item, "  /候").is_none());
        // Zero-count and shrunk-list selection moves never panic or stall.
        completion.move_selection(true, 0);
        assert_eq!(completion.selected, 0);
        completion.selected = 4;
        completion.move_selection(true, 2);
        assert_eq!(completion.selected, 0);
        // Out-of-bounds or mid-codepoint cursor safely yields no completion.
        completion.sync(text, text.len() + 1, false, None);
        assert!(completion.view(Some(&catalog), None).is_none());
    }

    #[test]
    fn plugin_command_rejects_empty_quoted_arguments() {
        let mut catalog = catalog();
        catalog.push(CommandDescriptor {
            name: "plugin".into(),
            description: "Manage plugins".into(),
            slash_command: "/plugin".into(),
            slash_aliases: Vec::new(),
            order: 28,
        });
        for raw in [
            r#"/plugin install """#,
            r#"/plugin marketplace add """#,
            r#"/plugin marketplace remove """#,
            r#"/plugin uninstall """#,
            r#"/plugin enable """#,
            r#"/plugin disable """#,
            r#"/plugin update """#,
            r#"/plugin marketplace update """#,
            r#"/plugin mcp approve """#,
            r#"/plugin mcp approve demo """#,
            r#"/plugin mcp revoke demo """#,
            r#"/plugin mcp revoke demo"#,
        ] {
            assert!(
                matches!(
                    classify(raw, Some(&catalog)),
                    Some(SharedCommand::Invalid(_))
                ),
                "expected invalid command for {raw}"
            );
        }
        assert_eq!(
            classify("/plugin mcp approve demo@m srv", Some(&catalog)),
            Some(SharedCommand::Plugin(PluginCommand::McpApprove {
                spec: "demo@m".into(),
                server_name: Some("srv".into()),
            }))
        );
        assert_eq!(
            classify("/plugin mcp approve demo@m", Some(&catalog)),
            Some(SharedCommand::Plugin(PluginCommand::McpApprove {
                spec: "demo@m".into(),
                server_name: None,
            }))
        );
        assert_eq!(
            classify("/plugin mcp revoke demo@m srv", Some(&catalog)),
            Some(SharedCommand::Plugin(PluginCommand::McpRevoke {
                spec: "demo@m".into(),
                server_name: "srv".into(),
            }))
        );
    }
}
