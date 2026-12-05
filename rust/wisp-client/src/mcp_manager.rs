//! Frontend-neutral `/mcp` workflow state machine and presentation helpers.

use crate::reducer::{McpChange, McpSignInState, SecretText, UiAction, UiState};
use crate::text_sanitize::sanitize_control_text;
use wisp_protocol::events::{
    McpServerLaunch, McpServerPreview, McpServerSnapshot, McpServerStatus, McpSignIn,
};

/// Largest environment value the backend accepts.
pub const MCP_ENV_VALUE_MAX_BYTES: usize = 16_384;
/// Largest header value the backend accepts, counted in bytes so it also fits
/// its character limit.
pub const MCP_HEADER_VALUE_MAX_BYTES: usize = 8_192;
/// Largest snippet the backend accepts, counted in bytes so it also fits its
/// character limit.
pub const MCP_SNIPPET_MAX_BYTES: usize = 65_536;
/// Most hinted tools one confirmation marks, so its list fits a docked panel and
/// can be confirmed; `h` again offers the rest.
pub const MARK_READ_ONLY_BATCH: usize = 8;

// Returned once per key or paste event and consumed immediately, so its size does not matter;
// boxing `UiAction` would only complicate the nested patterns callers match on.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum McpAction {
    None,
    Close,
    Dispatch(UiAction),
    DispatchAndClose(UiAction),
}

/// A choice with no default, armed only once painted.
#[derive(Default)]
pub struct McpPick {
    selected: Option<usize>,
    painted: bool,
    rendered: Option<usize>,
}

impl McpPick {
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn step(&mut self, forward: bool, count: usize) {
        if count == 0 {
            self.selected = None;
            return;
        }
        self.selected = Some(match (self.selected, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
        });
    }

    /// The currently highlighted choice if the panel showing it has been painted.
    pub fn chosen_selected(&self) -> Option<usize> {
        if !self.painted {
            return None;
        }
        self.selected.filter(|index| self.rendered == Some(*index))
    }

    /// The numbered choice if the panel showing it has been painted.
    pub fn chosen_index(&self, index: usize, count: usize) -> Option<usize> {
        if !self.painted || index >= count {
            return None;
        }
        Some(index)
    }

    pub fn invalidate(&mut self) {
        self.painted = false;
        self.rendered = None;
    }

    pub fn mark_painted(&mut self, visible: bool) {
        self.painted = visible;
        self.rendered = if visible { self.selected } else { None };
    }
}

/// What the current environment/header prompt asks for.
pub enum McpAsk<'a> {
    Env(&'a str),
    Header(&'a str),
}

enum EnvAnswer {
    Forward,
    Value(SecretText),
}

/// Asking, one at a time, for the values a snippet's server needs: how to
/// provide each environment variable, then each HTTP header's value. The
/// snippet's own values are never used: they are usually placeholders.
pub struct McpEnvStep {
    pub server: McpServerPreview,
    replace: bool,
    answers: Vec<(String, EnvAnswer)>,
    /// Header values entered so far, in `launch.header_names` order.
    headers: Vec<(String, SecretText)>,
    pick: McpPick,
    /// The value being typed, once the user chose to enter one. A header value
    /// is always typed.
    input: Option<String>,
}

impl McpEnvStep {
    pub fn pick(&self) -> &McpPick {
        &self.pick
    }

    pub fn input_char_count(&self) -> Option<usize> {
        self.input.as_ref().map(|value| value.chars().count())
    }

    fn new(server: McpServerPreview, replace: bool) -> Self {
        let mut step = Self {
            server,
            replace,
            answers: Vec::new(),
            headers: Vec::new(),
            pick: McpPick::default(),
            input: None,
        };
        step.begin_header();
        step
    }

    pub fn current(&self) -> McpAsk<'_> {
        let launch = &self.server.launch;
        match launch.env_names.get(self.answers.len()) {
            Some(name) => McpAsk::Env(name),
            None => McpAsk::Header(&launch.header_names[self.headers.len()]),
        }
    }

    /// The question being asked, counting from one, and how many there are.
    pub fn position(&self) -> (usize, usize) {
        let launch = &self.server.launch;
        (
            self.answers.len() + self.headers.len() + 1,
            launch.env_names.len() + launch.header_names.len(),
        )
    }

    pub fn finished(&self) -> bool {
        let launch = &self.server.launch;
        self.answers.len() == launch.env_names.len()
            && self.headers.len() == launch.header_names.len()
    }

    /// Start typing when the next question is a header's value.
    fn begin_header(&mut self) {
        if !self.finished() && matches!(self.current(), McpAsk::Header(_)) {
            self.input = Some(String::new());
        }
    }

    /// Build the add confirmation from a finished environment step: forwarded
    /// variables join `env_from`, and entered values travel separately.
    fn into_confirm(self) -> McpConfirm {
        let Self {
            server,
            replace,
            answers,
            headers,
            ..
        } = self;
        let mut launch = server.launch;
        let mut env = Vec::new();
        let mut env_names = Vec::new();
        for (name, answer) in answers {
            match answer {
                EnvAnswer::Forward => {
                    if !launch.env_from.contains(&name) {
                        launch.env_from.push(name);
                    }
                }
                EnvAnswer::Value(value) => {
                    env_names.push(name.clone());
                    env.push((name, value));
                }
            }
        }
        launch.env_names = env_names;
        launch.header_names = headers.iter().map(|(name, _)| name.clone()).collect();
        McpConfirm {
            kind: McpConfirmKind::Add {
                name: server.name,
                launch,
                env,
                headers,
                replace,
            },
            pick: McpPick::default(),
        }
    }
}

pub enum McpConfirmKind {
    Add {
        name: String,
        launch: McpServerLaunch,
        env: Vec<(String, SecretText)>,
        headers: Vec<(String, SecretText)>,
        replace: bool,
    },
    Enable {
        name: String,
        launch: McpServerLaunch,
    },
    Remove {
        name: String,
    },
    MarkReadOnly {
        name: String,
        tool_names: Vec<String>,
        /// Hinted tools left for a later confirmation.
        remaining: usize,
    },
    ApprovePluginMcp {
        plugin_id: String,
        server_name: String,
        launch: McpServerLaunch,
    },
}

impl McpConfirmKind {
    pub fn title(&self) -> String {
        match self {
            Self::Add { name, replace, .. } if *replace => format!("Replace MCP server {name}"),
            Self::Add { name, .. } => format!("Add MCP server {name}"),
            Self::Enable { name, .. } => format!("Enable MCP server {name}"),
            Self::Remove { name } => format!("Remove MCP server {name}"),
            Self::MarkReadOnly { name, .. } => format!("Mark {name} tools read-only"),
            Self::ApprovePluginMcp { server_name, .. } => {
                format!("Approve plugin MCP {server_name}")
            }
        }
    }

    pub fn choices(&self) -> [&'static str; 2] {
        match self {
            Self::Add { .. } => ["Save and connect", "Cancel"],
            Self::Enable { .. } => ["Enable and connect", "Cancel"],
            Self::Remove { .. } => ["Remove", "Keep"],
            Self::MarkReadOnly { .. } => ["Mark read-only", "Cancel"],
            Self::ApprovePluginMcp { .. } => ["Approve and connect", "Cancel"],
        }
    }

    pub fn footnote(&self) -> Option<&'static str> {
        match self {
            Self::Add { launch, .. } | Self::Enable { launch, .. } if launch.command.is_some() => {
                Some("Wisp runs this command every time it starts.")
            }
            Self::ApprovePluginMcp { launch, .. } if launch.command.is_some() => {
                Some("Wisp runs this command while this plugin is enabled.")
            }
            Self::Remove { .. } => Some("Its settings are deleted and the server stops."),
            _ => None,
        }
    }

    pub fn launch(&self) -> Option<&McpServerLaunch> {
        match self {
            Self::Add { launch, .. }
            | Self::Enable { launch, .. }
            | Self::ApprovePluginMcp { launch, .. } => Some(launch),
            Self::Remove { .. } | Self::MarkReadOnly { .. } => None,
        }
    }

    pub fn plugin_id(&self) -> Option<&str> {
        match self {
            Self::ApprovePluginMcp { plugin_id, .. } => Some(plugin_id),
            _ => None,
        }
    }

    /// The change confirming sends; it consumes the entered values.
    fn into_change(self) -> McpChange {
        match self {
            Self::Add {
                name,
                launch,
                env,
                headers,
                replace,
            } => McpChange::Add {
                name,
                launch,
                env,
                headers,
                replace,
            },
            Self::Enable { name, launch } => McpChange::SetEnabled {
                name,
                enabled: true,
                expected: Some(launch),
            },
            Self::Remove { name } => McpChange::Remove(name),
            Self::MarkReadOnly {
                name, tool_names, ..
            } => McpChange::MarkReadOnly { name, tool_names },
            Self::ApprovePluginMcp { .. } => {
                unreachable!("ApprovePluginMcp dispatches SetPluginMcpApproved")
            }
        }
    }
}

pub struct McpConfirm {
    pub kind: McpConfirmKind,
    pick: McpPick,
}

impl McpConfirm {
    pub fn pick(&self) -> &McpPick {
        &self.pick
    }
}

pub enum McpFlow {
    /// Waiting for the user to paste a snippet.
    Paste,
    /// The snippet was sent to the backend to be parsed.
    Previewing,
    Env(McpEnvStep),
    Confirm(McpConfirm),
}

#[derive(Default)]
pub struct McpManager {
    selected: Option<String>,
    /// The server painted as selected; `e`, `d`, `h`, `l`, and `o` act only on it.
    rendered: Option<String>,
    flow: Option<McpFlow>,
    notice: Option<String>,
    standalone_confirm: bool,
}

impl McpManager {
    /// Open directly on a standalone plugin-MCP launch confirmation flow.
    pub fn confirm_plugin_mcp(
        plugin_id: String,
        server_name: String,
        launch: McpServerLaunch,
    ) -> Self {
        Self {
            selected: None,
            rendered: None,
            flow: Some(McpFlow::Confirm(McpConfirm {
                kind: McpConfirmKind::ApprovePluginMcp {
                    plugin_id,
                    server_name,
                    launch,
                },
                pick: McpPick::default(),
            })),
            notice: None,
            standalone_confirm: true,
        }
    }

    /// Whether the workflow shows a docked panel instead of the server list.
    pub fn is_flow_active(&self) -> bool {
        self.flow.is_some()
    }

    pub fn is_typing_secret(&self) -> bool {
        matches!(
            self.flow,
            Some(McpFlow::Env(McpEnvStep { input: Some(_), .. }))
        )
    }

    pub fn is_awaiting_choice(&self) -> bool {
        !self.is_typing_secret() && matches!(self.flow, Some(McpFlow::Env(_) | McpFlow::Confirm(_)))
    }

    pub fn flow(&self) -> Option<&McpFlow> {
        self.flow.as_ref()
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub fn select_visible_server(&mut self, servers: &[McpServerSnapshot]) -> Option<usize> {
        if servers.is_empty() {
            return None;
        }
        let selected = self
            .selected
            .as_deref()
            .and_then(|name| servers.iter().position(|server| server.name == name))
            .unwrap_or(0);
        self.selected = Some(servers[selected].name.clone());
        Some(selected)
    }

    pub fn mark_browse_rendered(&mut self, name: Option<String>) {
        self.rendered = name;
    }

    pub fn mark_flow_painted(&mut self, visible: bool) {
        match &mut self.flow {
            Some(McpFlow::Env(step)) => step.pick.mark_painted(visible),
            Some(McpFlow::Confirm(confirm)) => confirm.pick.mark_painted(visible),
            _ => {}
        }
    }

    pub fn invalidate(&mut self) {
        self.rendered = None;
        match &mut self.flow {
            Some(McpFlow::Env(step)) => step.pick.invalidate(),
            Some(McpFlow::Confirm(confirm)) => confirm.pick.invalidate(),
            _ => {}
        }
    }

    /// Move past a finished snippet preview. Called before the view is measured
    /// and drawn, so the panel's height matches the step it shows.
    pub fn advance(&mut self, state: &UiState) {
        if !matches!(self.flow, Some(McpFlow::Previewing)) || state.mcp_preview.loading() {
            return;
        }
        if let Some(error) = &state.mcp_preview.error {
            self.notice = Some(error.clone());
            self.flow = Some(McpFlow::Paste);
            return;
        }
        let Some(servers) = state.mcp_preview.snapshot.as_deref() else {
            return;
        };
        let [server] = servers.as_slice() else {
            self.notice = Some(format!(
                "This snippet has {} servers. Paste one at a time, or run `wisp mcp import` \
                 to add several.",
                servers.len()
            ));
            self.flow = Some(McpFlow::Paste);
            return;
        };
        let replace = servers_of(state)
            .iter()
            .any(|known| known.name == server.name);
        let step = McpEnvStep::new(server.clone(), replace);
        self.notice = None;
        self.flow = Some(if step.finished() {
            McpFlow::Confirm(step.into_confirm())
        } else {
            McpFlow::Env(step)
        });
    }

    /// Show why the last request was not sent. A snippet that was not sent for
    /// reading returns to the paste step instead of waiting for a reply.
    pub fn request_rejected(&mut self, notice: &str) {
        if matches!(self.flow, Some(McpFlow::Previewing)) {
            self.flow = Some(McpFlow::Paste);
        }
        self.notice = Some(notice.to_owned());
    }

    /// Take a pasted snippet, or paste into the value being typed.
    pub fn handle_paste(&mut self, text: &str, state: &UiState) -> McpAction {
        match &mut self.flow {
            Some(McpFlow::Paste) => {
                if text.trim().is_empty() {
                    return McpAction::None;
                }
                // Its reply would be taken for this snippet's.
                if state.mcp_preview.loading() {
                    self.notice = Some("Still reading the previous snippet; paste again.".into());
                    return McpAction::None;
                }
                let Some(snippet) = SecretText::new(text.to_owned(), MCP_SNIPPET_MAX_BYTES) else {
                    self.notice = Some("The snippet is too large to read.".into());
                    return McpAction::None;
                };
                self.notice = None;
                self.flow = Some(McpFlow::Previewing);
                McpAction::Dispatch(UiAction::PreviewMcpSnippet(snippet))
            }
            Some(McpFlow::Env(step @ McpEnvStep { input: Some(_), .. })) => {
                let limit = if matches!(step.current(), McpAsk::Header(_)) {
                    MCP_HEADER_VALUE_MAX_BYTES
                } else {
                    MCP_ENV_VALUE_MAX_BYTES
                };
                let Some(value) = step.input.as_mut() else {
                    return McpAction::None;
                };
                // A copied token often ends with a newline; keep the value on one line.
                for character in text.chars().filter(|character| !character.is_control()) {
                    if value.len() + character.len_utf8() > limit {
                        break;
                    }
                    value.push(character);
                }
                McpAction::None
            }
            _ => McpAction::None,
        }
    }

    pub fn escape(&mut self, state: &UiState) -> McpAction {
        self.advance(state);
        match self.flow.take() {
            Some(McpFlow::Paste | McpFlow::Previewing) => {
                self.notice = None;
                McpAction::None
            }
            Some(McpFlow::Env(mut step)) => {
                if step.input.is_some() {
                    if matches!(step.current(), McpAsk::Header(_)) {
                        // A header has no other way to be provided, so Esc stops adding.
                        return McpAction::None;
                    }
                    step.input = None;
                    step.pick.invalidate();
                    self.flow = Some(Self::next_env_flow(step));
                }
                McpAction::None
            }
            Some(McpFlow::Confirm(_)) => {
                if self.standalone_confirm {
                    McpAction::Close
                } else {
                    McpAction::None
                }
            }
            None => {
                // Esc first stops waiting for a sign-in; once that was asked for, it
                // closes the view while the cancel finishes.
                if state
                    .mcp_sign_in
                    .as_ref()
                    .is_some_and(|sign_in| !sign_in.cancel_requested)
                {
                    McpAction::Dispatch(UiAction::CancelMcpSignIn)
                } else {
                    McpAction::Close
                }
            }
        }
    }

    pub fn refresh(&self) -> McpAction {
        if self.flow.is_none() {
            McpAction::Dispatch(UiAction::LoadMcpStatus)
        } else {
            McpAction::None
        }
    }

    pub fn reconnect(&self) -> McpAction {
        if self.flow.is_none() {
            McpAction::Dispatch(UiAction::ChangeMcpServers(McpChange::Reconnect))
        } else {
            McpAction::None
        }
    }

    pub fn begin_add(&mut self, state: &UiState) {
        if self.flow.is_none() && self.ready_for_change(state) {
            self.notice = None;
            self.flow = Some(McpFlow::Paste);
        }
    }

    pub fn sign_in(&mut self, state: &UiState) -> McpAction {
        self.sign_in_or_out(true, state)
    }

    pub fn sign_out(&mut self, state: &UiState) -> McpAction {
        self.sign_in_or_out(false, state)
    }

    fn sign_in_or_out(&mut self, login: bool, state: &UiState) -> McpAction {
        if self.flow.is_some() {
            return McpAction::None;
        }
        let Some(server) = self.rendered_server(state) else {
            return McpAction::None;
        };
        let change = match (login, server.sign_in) {
            (true, Some(_)) => McpChange::Login(server.name.clone()),
            // A disabled or failed server may still have a saved sign-in.
            (false, Some(_)) => McpChange::Logout(server.name.clone()),
            (true, None) => {
                let has_url = server
                    .launch
                    .as_ref()
                    .is_some_and(|launch| launch.url.is_some());
                self.notice = Some(if has_url {
                    "This server sends its own Authorization header, so it does not sign in.".into()
                } else {
                    "Only servers added by URL sign in. To use a hosted server's OAuth, \
                     remove this one and add the server by its URL."
                        .into()
                });
                return McpAction::None;
            }
            (false, None) => {
                self.notice = Some(format!("{} does not sign in.", server.name));
                return McpAction::None;
            }
        };
        if !self.ready_for_change(state) {
            return McpAction::None;
        }
        self.notice = None;
        McpAction::Dispatch(UiAction::ChangeMcpServers(change))
    }

    pub fn begin_mark_read_only(&mut self, state: &UiState) {
        if self.flow.is_some() {
            return;
        }
        let Some(server) = self.rendered_server(state) else {
            return;
        };
        let hinted = &server.read_only_hint_tool_names;
        if hinted.is_empty() {
            self.notice = Some(format!(
                "{} does not say any other tool is read-only.",
                server.name
            ));
            return;
        }
        let name = server.name.clone();
        let tool_names: Vec<String> = hinted.iter().take(MARK_READ_ONLY_BATCH).cloned().collect();
        let remaining = hinted.len() - tool_names.len();
        if !self.ready_for_change(state) {
            return;
        }
        self.open_confirm(McpConfirmKind::MarkReadOnly {
            name,
            tool_names,
            remaining,
        });
    }

    pub fn begin_remove(&mut self, state: &UiState) {
        if self.flow.is_some() {
            return;
        }
        let Some(name) = self.rendered_server(state).map(|s| s.name.clone()) else {
            return;
        };
        if !self.ready_for_change(state) {
            return;
        }
        self.open_confirm(McpConfirmKind::Remove { name });
    }

    pub fn toggle_enabled(&mut self, state: &UiState) -> McpAction {
        if self.flow.is_some() {
            return McpAction::None;
        }
        let Some(server) = self.rendered_server(state) else {
            return McpAction::None;
        };
        let name = server.name.clone();
        let disabling = server.status != McpServerStatus::Disabled;
        // A change made without a confirmation reports busy itself.
        if disabling {
            return McpAction::Dispatch(UiAction::ChangeMcpServers(McpChange::SetEnabled {
                name,
                enabled: false,
                expected: None,
            }));
        }
        let launch = server.launch.clone();
        if !self.ready_for_change(state) {
            return McpAction::None;
        }
        match launch {
            Some(launch) => self.open_confirm(McpConfirmKind::Enable { name, launch }),
            None => {
                self.notice = Some("Refresh with r to see what this server runs first.".into());
            }
        }
        McpAction::None
    }

    pub fn move_selection(&mut self, forward: bool, state: &UiState) -> bool {
        if self.flow.is_some() {
            return false;
        }
        let servers = servers_of(state);
        let names: Vec<&str> = servers.iter().map(|server| server.name.as_str()).collect();
        if names.is_empty() {
            return false;
        }
        let current = self
            .selected
            .as_deref()
            .and_then(|name| names.iter().position(|known| *known == name))
            .unwrap_or(0);
        let next = if forward {
            (current + 1).min(names.len() - 1)
        } else {
            current.saturating_sub(1)
        };
        self.selected = Some(names[next].to_owned());
        // `e`, `d`, `h`, `l`, `o` must wait for the new selection to be painted.
        self.rendered = None;
        true
    }

    pub fn step_choice(&mut self, forward: bool) -> bool {
        match &mut self.flow {
            Some(McpFlow::Env(step)) if step.input.is_none() => {
                step.pick.step(forward, 2);
                true
            }
            Some(McpFlow::Confirm(confirm)) => {
                confirm.pick.step(forward, 2);
                true
            }
            _ => false,
        }
    }

    pub fn choose_index(&mut self, index: usize) -> McpAction {
        match self.flow.take() {
            Some(McpFlow::Env(step)) if step.input.is_none() => {
                let picked = step.pick.chosen_index(index, 2);
                self.apply_env_choice(step, picked)
            }
            Some(McpFlow::Confirm(confirm)) => {
                let picked = confirm.pick.chosen_index(index, 2);
                self.apply_confirm_choice(confirm, picked)
            }
            other => {
                self.flow = other;
                McpAction::None
            }
        }
    }

    pub fn confirm_choice(&mut self) -> McpAction {
        match self.flow.take() {
            Some(McpFlow::Env(step)) if step.input.is_none() => {
                let picked = step.pick.chosen_selected();
                self.apply_env_choice(step, picked)
            }
            Some(McpFlow::Confirm(confirm)) => {
                let picked = confirm.pick.chosen_selected();
                self.apply_confirm_choice(confirm, picked)
            }
            other => {
                self.flow = other;
                McpAction::None
            }
        }
    }

    pub fn push_secret_char(&mut self, character: char) -> bool {
        let Some(McpFlow::Env(step)) = &mut self.flow else {
            return false;
        };
        let header = matches!(step.current(), McpAsk::Header(_));
        let Some(value) = &mut step.input else {
            return false;
        };
        let limit = if header {
            MCP_HEADER_VALUE_MAX_BYTES
        } else {
            MCP_ENV_VALUE_MAX_BYTES
        };
        if value.len() + character.len_utf8() <= limit {
            value.push(character);
        }
        true
    }

    pub fn backspace_secret(&mut self) -> bool {
        let Some(McpFlow::Env(step)) = &mut self.flow else {
            return false;
        };
        let Some(value) = &mut step.input else {
            return false;
        };
        value.pop();
        true
    }

    pub fn submit_secret(&mut self) -> bool {
        let Some(McpFlow::Env(mut step)) = self.flow.take() else {
            return false;
        };
        if step.input.is_none() {
            self.flow = Some(McpFlow::Env(step));
            return false;
        }
        let header = matches!(step.current(), McpAsk::Header(_));
        let mut typed = step.input.take().unwrap_or_default();
        if header {
            // HTTP refuses surrounding spaces, and a copied token
            // often has one; an empty value can never be sent.
            typed = typed.trim_matches([' ', '\t']).to_owned();
        }
        let limit = if header {
            MCP_HEADER_VALUE_MAX_BYTES
        } else {
            MCP_ENV_VALUE_MAX_BYTES
        };
        let secret = if header && typed.is_empty() {
            None
        } else {
            SecretText::env_value(typed, limit)
        };
        let name = match step.current() {
            McpAsk::Env(name) | McpAsk::Header(name) => name.to_owned(),
        };
        match secret {
            Some(secret) if header => step.headers.push((name, secret)),
            Some(secret) => {
                step.answers.push((name, EnvAnswer::Value(secret)));
                step.pick = McpPick::default();
            }
            None => step.input = Some(String::new()),
        }
        step.begin_header();
        self.flow = Some(Self::next_env_flow(step));
        true
    }

    fn apply_env_choice(&mut self, mut step: McpEnvStep, picked: Option<usize>) -> McpAction {
        match picked {
            Some(0) => {
                if let McpAsk::Env(name) = step.current() {
                    let name = name.to_owned();
                    step.answers.push((name, EnvAnswer::Forward));
                }
                step.pick = McpPick::default();
                step.begin_header();
            }
            Some(_) => {
                step.pick.invalidate();
                step.input = Some(String::new());
            }
            None => {}
        }
        self.flow = Some(Self::next_env_flow(step));
        McpAction::None
    }

    fn apply_confirm_choice(&mut self, confirm: McpConfirm, picked: Option<usize>) -> McpAction {
        match picked {
            Some(0) => match confirm.kind {
                McpConfirmKind::ApprovePluginMcp {
                    plugin_id,
                    server_name,
                    launch,
                } => McpAction::DispatchAndClose(UiAction::SetPluginMcpApproved {
                    spec: plugin_id,
                    server_name,
                    approved: true,
                    expected: Some(launch),
                }),
                other => {
                    if let McpConfirmKind::Add { name, .. } = &other {
                        self.selected = Some(name.clone());
                    }
                    let change = other.into_change();
                    McpAction::Dispatch(UiAction::ChangeMcpServers(change))
                }
            },
            Some(_) => {
                if self.standalone_confirm {
                    McpAction::Close
                } else {
                    McpAction::None
                }
            }
            None => {
                self.flow = Some(McpFlow::Confirm(confirm));
                McpAction::None
            }
        }
    }

    fn rendered_server<'a>(&self, state: &'a UiState) -> Option<&'a McpServerSnapshot> {
        let servers = servers_of(state);
        self.rendered
            .as_deref()
            .and_then(|name| servers.iter().find(|server| server.name == name))
    }

    /// Whether a change can start now, so a confirmation is not built (and
    /// values typed) only to be refused. Sets a notice when it cannot.
    fn ready_for_change(&mut self, state: &UiState) -> bool {
        let reason = if state.mcp.loading() {
            "Wait for the current MCP update to finish."
        } else if !state.can_select_model() {
            "Finish the current operation before changing MCP servers."
        } else {
            return true;
        };
        self.notice = Some(reason.into());
        false
    }

    fn open_confirm(&mut self, kind: McpConfirmKind) {
        self.notice = None;
        self.flow = Some(McpFlow::Confirm(McpConfirm {
            kind,
            pick: McpPick::default(),
        }));
    }

    fn next_env_flow(step: McpEnvStep) -> McpFlow {
        if step.finished() {
            McpFlow::Confirm(step.into_confirm())
        } else {
            McpFlow::Env(step)
        }
    }
}

pub fn servers_of(state: &UiState) -> &[McpServerSnapshot] {
    state
        .mcp
        .snapshot
        .as_deref()
        .map_or(&[][..], |snapshot| snapshot.servers.as_slice())
}

/// What a sign-in in progress waits for. The sign-in page's address is shown
/// whole, so it can be copied when no browser opened; the browser must run on
/// this machine, because the page returns to a local address.
pub fn sign_in_detail(sign_in: &McpSignInState) -> Vec<String> {
    match &sign_in.url {
        Some(url) => vec![
            "If no browser opened, open this address in a browser on this machine:".into(),
            url.clone(),
        ],
        None => vec!["Finding the sign-in page…".into()],
    }
}

/// What a server runs, how its environment is set, its error, and its tools.
pub fn server_detail(server: &McpServerSnapshot) -> Vec<String> {
    let mut rows = server.launch.as_ref().map(launch_rows).unwrap_or_default();
    if let Some(error) = &server.error {
        rows.push(error.clone());
    }
    match server.sign_in {
        Some(McpSignIn::Required) => rows.push("Press l to sign in.".into()),
        Some(McpSignIn::SignedIn) => rows.push("Signed in; press o to sign out.".into()),
        Some(McpSignIn::Available) => {
            rows.push("Press l to sign in, if the server asks for it.".into());
        }
        None => {}
    }
    if !server.tool_names.is_empty() {
        // Only read-only tools can be called from a subagent or in plan mode.
        // The mark leads, so a long name wraps after it.
        rows.push("tools (read = read-only, set by tool_safety; c reconnects):".into());
        if !server.read_only_hint_tool_names.is_empty() {
            rows.push("(hint = the server says read-only; press h to mark it so)".into());
        }
        rows.extend(server.tool_names.iter().map(|name| {
            let mark = if server.read_only_tool_names.contains(name) {
                "read "
            } else if server.read_only_hint_tool_names.contains(name) {
                "hint "
            } else {
                "     "
            };
            format!("  {mark}{name}")
        }));
    }
    rows
}

pub fn launch_rows(launch: &McpServerLaunch) -> Vec<String> {
    let mut rows = Vec::new();
    match (&launch.command, &launch.url) {
        (Some(command), _) => rows.push(format!("runs: {}", shell_display(command, &launch.args))),
        (None, Some(url)) => rows.push(format!("connects to: {url}")),
        (None, None) => {}
    }
    if !launch.env_names.is_empty() {
        rows.push(format!(
            "sets: {} (values hidden)",
            launch.env_names.join(", ")
        ));
    }
    if !launch.env_from.is_empty() {
        rows.push(format!("forwards: {}", launch.env_from.join(", ")));
    }
    if !launch.header_names.is_empty() {
        rows.push(format!(
            "sends headers: {} (values hidden)",
            launch.header_names.join(", ")
        ));
    }
    let host = launch.url.as_deref().map(url_host).unwrap_or_default();
    for header in &launch.headers_from {
        rows.push(header_forward_row(&header.header, &header.variable, host));
    }
    rows
}

/// One forwarded header: which variable's value leaves the machine, and for
/// which host. Both are named on one row so neither can be missed.
pub fn header_forward_row(header: &str, variable: &str, host: &str) -> String {
    format!("sends ${variable} to {host} in header {header}")
}

/// The host (and port) part of an absolute URL.
pub fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Split a `headers_from` value, `${VAR}` or `Scheme ${VAR}`, into its scheme
/// and variable, or None when it has any other shape.
pub fn parse_header_template(template: &str) -> Option<(Option<&str>, &str)> {
    let (scheme, reference) = match template.split_once(' ') {
        Some((scheme, reference)) => (Some(scheme), reference),
        None => (None, template),
    };
    if let Some(scheme) = scheme {
        if scheme.is_empty()
            || scheme.len() > 20
            || !scheme.chars().all(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
    }
    let variable = reference.strip_prefix("${")?.strip_suffix('}')?;
    let mut characters = variable.chars();
    let valid = characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some((scheme, variable))
}

/// Quote a command line the way a POSIX shell would read it back.
pub fn shell_display(command: &str, args: &[String]) -> String {
    std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .map(|word| {
            let plain = !word.is_empty()
                && word.chars().all(|character| {
                    character.is_ascii_alphanumeric() || "@%_+=:,./-".contains(character)
                });
            if plain {
                word.to_owned()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Format an arbitrary confirmation/detail string as terminal-safe text.
pub fn sanitize_detail(content: &str) -> String {
    sanitize_control_text(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wisp_protocol::events::McpStatusSnapshot;

    const SECRET: &str = "s3cret-sentinel";

    fn launch(command: &str, args: &[&str]) -> McpServerLaunch {
        McpServerLaunch {
            command: Some(command.into()),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            url: None,
            ..Default::default()
        }
    }

    fn server(name: &str, status: McpServerStatus, launch: McpServerLaunch) -> McpServerSnapshot {
        McpServerSnapshot {
            name: name.into(),
            status,
            tool_names: vec![format!("mcp__{name}__search")],
            read_only_tool_names: Vec::new(),
            read_only_hint_tool_names: Vec::new(),
            error: None,
            launch: Some(launch),
            sign_in: None,
        }
    }

    fn state(servers: Vec<McpServerSnapshot>) -> UiState {
        let mut state = UiState::unconfigured();
        state.input_ready = true;
        state.mcp.snapshot = Some(Arc::new(McpStatusSnapshot { servers }));
        state
    }

    #[test]
    fn snippet_env_header_and_confirmation_preserve_secrets_and_paint_guards() {
        let mut state = state(vec![server(
            "github",
            McpServerStatus::Connected,
            launch("npx", &["github"]),
        )]);
        let mut manager = McpManager::default();
        // Cannot begin remove until browse row is rendered.
        manager.begin_remove(&state);
        assert!(!manager.is_flow_active());
        manager.mark_browse_rendered(Some("github".into()));
        manager.begin_remove(&state);
        assert!(manager.is_flow_active());
        // Cannot confirm before painted.
        assert!(matches!(manager.choose_index(0), McpAction::None));
        manager.step_choice(true);
        assert!(matches!(manager.confirm_choice(), McpAction::None));
        assert!(matches!(manager.escape(&state), McpAction::None));
        assert!(!manager.is_flow_active());

        // Add flow with one env var and one HTTP header.
        manager.begin_add(&state);
        let snippet = format!(
            r#"{{"mcpServers": {{"linear": {{"url": "https://mcp.linear.app/mcp", "env": {{"TOKEN": "{SECRET}"}}}}}}}}"#
        );
        let action = manager.handle_paste(&snippet, &state);
        assert!(!format!("{action:?}").contains(SECRET));
        assert!(matches!(
            action,
            McpAction::Dispatch(UiAction::PreviewMcpSnippet(_))
        ));

        state.mcp_preview.snapshot = Some(Arc::new(vec![McpServerPreview {
            name: "linear".into(),
            launch: McpServerLaunch {
                url: Some("https://mcp.linear.app/mcp".into()),
                env_names: vec!["TOKEN".into()],
                header_names: vec!["X-Team".into()],
                ..Default::default()
            },
        }]));
        manager.advance(&state);
        assert!(manager.is_awaiting_choice());
        manager.mark_flow_painted(true);
        manager.choose_index(1);
        assert!(manager.is_typing_secret());
        for ch in SECRET.chars() {
            assert!(manager.push_secret_char(ch));
        }
        assert!(manager.submit_secret());
        // Advances immediately to required HTTP header input.
        assert!(manager.is_typing_secret());
        // Empty header is rejected.
        manager.handle_paste("   \n", &state);
        assert!(manager.submit_secret());
        assert!(manager.is_typing_secret());

        manager.handle_paste(&format!("  {SECRET}  "), &state);
        assert!(manager.submit_secret());
        assert!(matches!(manager.flow(), Some(McpFlow::Confirm(_))));

        // Confirm requires paint before acting.
        assert!(matches!(manager.choose_index(0), McpAction::None));
        manager.mark_flow_painted(true);
        let action = manager.choose_index(0);
        assert!(!format!("{action:?}").contains(SECRET));
        let McpAction::Dispatch(UiAction::ChangeMcpServers(McpChange::Add {
            name,
            env,
            headers,
            ..
        })) = action
        else {
            panic!("expected add change");
        };
        assert_eq!(name, "linear");
        assert_eq!(env[0].1.as_str(), SECRET);
        assert_eq!(headers[0].1.as_str(), SECRET);
    }

    #[test]
    fn launch_rows_and_header_templates_format_deterministically() {
        let launch = McpServerLaunch {
            url: Some("https://mcp.linear.app:8443/mcp".into()),
            header_names: vec!["X-Workspace".into()],
            headers_from: vec![wisp_protocol::events::McpHeaderFrom {
                header: "Authorization".into(),
                variable: "LINEAR_API_KEY".into(),
                scheme: Some("Bearer".into()),
            }],
            ..Default::default()
        };
        assert_eq!(
            launch_rows(&launch),
            vec![
                "connects to: https://mcp.linear.app:8443/mcp".to_owned(),
                "sends headers: X-Workspace (values hidden)".to_owned(),
                "sends $LINEAR_API_KEY to mcp.linear.app:8443 in header Authorization".to_owned(),
            ]
        );
        assert_eq!(
            parse_header_template("Bearer ${LINEAR_API_KEY}"),
            Some((Some("Bearer"), "LINEAR_API_KEY"))
        );
        assert_eq!(parse_header_template("Bearer abc"), None);
        assert_eq!(shell_display("npx", &["a b".into()]), "npx 'a b'");
    }

    #[test]
    fn env_choice_paint_guard_resets_across_input_roundtrip_and_empty_slices_do_not_panic() {
        let mut state = state(Vec::new());
        let mut manager = McpManager::default();
        assert_eq!(manager.select_visible_server(&[]), None);
        let mut pick = McpPick::default();
        pick.step(true, 0);
        assert_eq!(pick.selected(), None);

        manager.begin_add(&state);
        manager.handle_paste(r#"{"mcpServers": {"docs": {}}}"#, &state);
        state.mcp_preview.snapshot = Some(Arc::new(vec![McpServerPreview {
            name: "docs".into(),
            launch: McpServerLaunch {
                command: Some("npx".into()),
                env_names: vec!["TOKEN".into()],
                ..Default::default()
            },
        }]));
        manager.advance(&state);
        manager.mark_flow_painted(true);
        manager.choose_index(1);
        assert!(manager.is_typing_secret());
        manager.escape(&state);
        assert!(manager.is_awaiting_choice());
        // Returning from secret entry invalidates the previous choice paint.
        manager.choose_index(0);
        assert!(manager.is_awaiting_choice());
        manager.step_choice(true);
        assert!(matches!(manager.confirm_choice(), McpAction::None));
        assert!(manager.is_awaiting_choice());

        manager.mark_flow_painted(true);
        manager.choose_index(0);
        assert!(matches!(manager.flow(), Some(McpFlow::Confirm(_))));
    }

    #[test]
    fn standalone_plugin_mcp_confirmation_arms_on_paint_and_closes_on_escape() {
        let launch = McpServerLaunch {
            command: Some("uvx".into()),
            args: vec!["demo-server".into()],
            ..Default::default()
        };
        let mut manager =
            McpManager::confirm_plugin_mcp("demo@market".into(), "demo-mcp".into(), launch.clone());
        assert!(manager.is_awaiting_choice());
        // Unpainted confirm never fires accidentally.
        assert!(matches!(manager.confirm_choice(), McpAction::None));
        assert!(manager.is_awaiting_choice());

        manager.mark_flow_painted(true);
        let McpAction::DispatchAndClose(UiAction::SetPluginMcpApproved {
            spec,
            server_name,
            approved,
            expected,
        }) = manager.choose_index(0)
        else {
            panic!("expected DispatchAndClose approval action");
        };
        assert_eq!(spec, "demo@market");
        assert_eq!(server_name, "demo-mcp");
        assert!(approved);
        assert_eq!(expected, Some(launch.clone()));

        let state = state(Vec::new());
        let mut manager_esc =
            McpManager::confirm_plugin_mcp("demo@market".into(), "demo-mcp".into(), launch);
        assert!(matches!(manager_esc.escape(&state), McpAction::Close));
    }
}
