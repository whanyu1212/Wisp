//! Configurable application actions and their terminal key chords.

use std::collections::HashSet;
use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};

const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_CONFIG_ENTRIES: usize = 64;
const MAX_CHORDS_PER_ACTION: usize = 8;
const MAX_CHORD_CHARS: usize = 64;
const MAX_DIAGNOSTIC_CHARS: usize = 512;
/// Actions whose defaults were added or changed recently; user overrides take
/// precedence over these defaults so existing configs never break on upgrade.
const RECENT_DEFAULTS: [Action; 6] = [
    Action::TogglePanel,
    Action::BackgroundCommand,
    Action::CopyLastResponse,
    Action::TurnDiff,
    Action::AttachShellOutput,
    Action::Find,
];

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Action {
    Submit,
    AlternateSubmit,
    Newline,
    RestoreQueue,
    History,
    ToggleTheme,
    Browse,
    CopyLastResponse,
    TurnDiff,
    PageUp,
    PageDown,
    Home,
    Tail,
    LineUp,
    LineDown,
    ManageQueue,
    TogglePanel,
    FocusPanel,
    SessionTree,
    ExternalEditor,
    BackgroundCommand,
    FocusBackground,
    AttachShellOutput,
    Find,
}

impl Action {
    pub(crate) const ALL: [Self; 24] = [
        Self::Submit,
        Self::AlternateSubmit,
        Self::Newline,
        Self::RestoreQueue,
        Self::History,
        Self::ToggleTheme,
        Self::Browse,
        Self::CopyLastResponse,
        Self::TurnDiff,
        Self::PageUp,
        Self::PageDown,
        Self::Home,
        Self::Tail,
        Self::LineUp,
        Self::LineDown,
        Self::ManageQueue,
        Self::TogglePanel,
        Self::FocusPanel,
        Self::SessionTree,
        Self::ExternalEditor,
        Self::BackgroundCommand,
        Self::FocusBackground,
        Self::AttachShellOutput,
        Self::Find,
    ];

    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Submit => "prompt.submit",
            Self::AlternateSubmit => "prompt.alternate_submit",
            Self::Newline => "prompt.newline",
            Self::RestoreQueue => "queue.restore",
            Self::ManageQueue => "queue.manage",
            Self::TogglePanel => "panel.toggle",
            Self::FocusPanel => "panel.focus",
            Self::SessionTree => "session.tree",
            Self::ExternalEditor => "prompt.external_editor",
            Self::BackgroundCommand => "run.background",
            Self::FocusBackground => "panel.background",
            Self::AttachShellOutput => "shell.attach_output",
            Self::History => "history.open",
            Self::Find => "transcript.find",
            Self::ToggleTheme => "theme.toggle",
            Self::Browse => "transcript.browse",
            Self::CopyLastResponse => "transcript.copy_last_response",
            Self::TurnDiff => "transcript.turn_diff",
            Self::PageUp => "transcript.page_up",
            Self::PageDown => "transcript.page_down",
            Self::Home => "transcript.home",
            Self::Tail => "transcript.tail",
            Self::LineUp => "transcript.line_up",
            Self::LineDown => "transcript.line_down",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Submit => "Send prompt or queue a follow-up",
            Self::AlternateSubmit => "Insert a newline or steer an active run",
            Self::Newline => "Insert a newline",
            Self::RestoreQueue => "Restore the newest queued prompt",
            Self::ManageQueue => "Inspect and manage queues (/queue)",
            Self::TogglePanel => "Show or hide the side panel",
            Self::FocusPanel => "Focus the side panel (Esc returns to the composer)",
            Self::SessionTree => "Open the session tree to switch branches (/tree)",
            Self::ExternalEditor => "Edit the draft, or open a browsed card's file, in $EDITOR",
            Self::BackgroundCommand => "Move the running shell command to the background",
            Self::FocusBackground => {
                "Focus the side panel's background processes (Down from an empty prompt)"
            }
            Self::AttachShellOutput => {
                "Attach or detach the latest ! shell output to the next prompt"
            }
            Self::History => "Open prompt history",
            Self::Find => "Find in transcript",
            Self::ToggleTheme => "Switch between light and dark",
            Self::Browse => "Browse and copy transcript items",
            Self::CopyLastResponse => "Copy the last assistant response",
            Self::TurnDiff => "Open /diff filtered to the latest editing turn",
            Self::PageUp => "Scroll transcript up one page",
            Self::PageDown => "Scroll transcript down one page",
            Self::Home => "Go to the start of the transcript",
            Self::Tail => "Follow the transcript tail",
            Self::LineUp => "Scroll transcript up one line",
            Self::LineDown => "Scroll transcript down one line",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.id() == id)
    }

    const fn required(self) -> bool {
        matches!(self, Self::Submit | Self::Newline)
    }

    const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Chord {
    code: KeyCode,
    modifiers: KeyModifiers,
    control_with_extras: bool,
    label: String,
}

impl Chord {
    fn exact(code: KeyCode, modifiers: KeyModifiers, label: &str) -> Self {
        Self {
            code,
            modifiers,
            control_with_extras: false,
            label: label.into(),
        }
    }

    fn hidden_exact(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self::exact(code, modifiers, "")
    }

    fn control_alias(code: KeyCode, label: &str) -> Self {
        Self {
            code,
            modifiers: KeyModifiers::CONTROL,
            control_with_extras: true,
            label: label.into(),
        }
    }

    fn matches(&self, key: KeyEvent) -> bool {
        same_code(&self.code, &key.code)
            && if self.control_with_extras {
                key.modifiers.contains(KeyModifiers::CONTROL)
            } else {
                key.modifiers == self.modifiers
            }
    }

    fn overlaps(&self, other: &Self) -> bool {
        if !same_code(&self.code, &other.code) {
            return false;
        }
        match (self.control_with_extras, other.control_with_extras) {
            (false, false) => self.modifiers == other.modifiers,
            (true, false) => other.modifiers.contains(KeyModifiers::CONTROL),
            (false, true) => self.modifiers.contains(KeyModifiers::CONTROL),
            (true, true) => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HelpEntry {
    pub action: Action,
    pub id: &'static str,
    pub description: &'static str,
    pub label: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Bindings {
    chords: Vec<Vec<Chord>>,
}

struct RawOverrides(Vec<(String, Vec<String>)>);

impl<'de> Deserialize<'de> for RawOverrides {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OverridesVisitor;

        impl<'de> Visitor<'de> for OverridesVisitor {
            type Value = RawOverrides;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object mapping action IDs to chord arrays")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = Vec::<(String, Vec<String>)>::new();
                while let Some((id, chords)) = map.next_entry()? {
                    if entries.len() == MAX_CONFIG_ENTRIES {
                        return Err(de::Error::custom(format_args!(
                            "keybinding configuration has more than {MAX_CONFIG_ENTRIES} entries"
                        )));
                    }
                    if entries.iter().any(|(existing, _)| existing == &id) {
                        return Err(de::Error::custom(format_args!(
                            "duplicate keybinding action `{id}`"
                        )));
                    }
                    entries.push((id, chords));
                }
                Ok(RawOverrides(entries))
            }
        }

        deserializer.deserialize_map(OverridesVisitor)
    }
}

impl Default for Bindings {
    fn default() -> Self {
        use Action::*;

        let mut chords = vec![Vec::new(); Action::ALL.len()];
        chords[Submit.index()] = vec![
            Chord::exact(KeyCode::Enter, KeyModifiers::NONE, "Enter"),
            Chord::hidden_exact(KeyCode::Enter, KeyModifiers::CONTROL),
        ];
        chords[AlternateSubmit.index()] =
            vec![Chord::exact(KeyCode::Enter, KeyModifiers::ALT, "Alt+Enter")];
        chords[Newline.index()] = vec![
            Chord::exact(KeyCode::Enter, KeyModifiers::SHIFT, "Shift+Enter"),
            Chord::control_alias(KeyCode::Char('j'), "Ctrl+J"),
            Chord::hidden_exact(KeyCode::Enter, KeyModifiers::SHIFT | KeyModifiers::ALT),
            Chord::hidden_exact(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            Chord::hidden_exact(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::ALT),
            Chord::hidden_exact(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT,
            ),
        ];
        chords[RestoreQueue.index()] = vec![Chord::exact(KeyCode::Up, KeyModifiers::ALT, "Alt+Up")];
        chords[Find.index()] = vec![Chord::exact(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL,
            "Ctrl+F",
        )];
        chords[History.index()] = vec![Chord::exact(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL,
            "Ctrl+R",
        )];
        // Ctrl+T opens the session tree; the theme toggle has no default chord and
        // stays a `theme.toggle` binding away, with /theme to browse themes.
        chords[SessionTree.index()] = vec![Chord::exact(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
            "Ctrl+T",
        )];
        chords[ExternalEditor.index()] = vec![Chord::exact(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
            "Ctrl+O",
        )];
        chords[Browse.index()] = vec![Chord::exact(KeyCode::F(6), KeyModifiers::NONE, "F6")];
        chords[CopyLastResponse.index()] =
            vec![Chord::exact(KeyCode::Char('y'), KeyModifiers::ALT, "Alt+Y")];
        chords[TurnDiff.index()] =
            vec![Chord::exact(KeyCode::Char('g'), KeyModifiers::ALT, "Alt+G")];
        chords[FocusPanel.index()] = vec![Chord::exact(KeyCode::F(8), KeyModifiers::NONE, "F8")];
        chords[TogglePanel.index()] = vec![Chord::exact(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
            "Ctrl+P",
        )];
        // Ctrl+B, as other coding agents use it; tmux users press it twice.
        chords[BackgroundCommand.index()] = vec![Chord::exact(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL,
            "Ctrl+B",
        )];
        chords[AttachShellOutput.index()] =
            vec![Chord::exact(KeyCode::Char('s'), KeyModifiers::ALT, "Alt+S")];
        chords[PageUp.index()] = vec![Chord::exact(KeyCode::PageUp, KeyModifiers::NONE, "PgUp")];
        chords[PageDown.index()] =
            vec![Chord::exact(KeyCode::PageDown, KeyModifiers::NONE, "PgDn")];
        chords[Home.index()] = vec![Chord::control_alias(KeyCode::Home, "Ctrl+Home")];
        chords[Tail.index()] = vec![Chord::control_alias(KeyCode::End, "Ctrl+End")];
        chords[LineUp.index()] = vec![Chord::control_alias(KeyCode::Up, "Ctrl+Up")];
        chords[LineDown.index()] = vec![Chord::control_alias(KeyCode::Down, "Ctrl+Down")];
        Self { chords }
    }
}

impl Bindings {
    /// Resolve a complete binding set from a JSON object of action overrides.
    ///
    /// Missing actions keep their defaults. An array replaces an action's
    /// complete default chord list, and an empty array unbinds an optional
    /// action. A configured chord takes precedence over the default of an action
    /// in `RECENT_DEFAULTS`, so those new defaults never invalidate a configuration
    /// that worked before them. Any invalid member rejects the complete set.
    pub(crate) fn from_json(json: &str) -> Result<Self, String> {
        if json.len() > MAX_CONFIG_BYTES {
            return Err(diagnostic(format_args!(
                "keybinding configuration exceeds {MAX_CONFIG_BYTES} bytes"
            )));
        }
        let RawOverrides(overrides) = serde_json::from_str(json)
            .map_err(|error| diagnostic(format_args!("invalid keybinding JSON: {error}")))?;

        let mut resolved = Self::default();
        let mut configured = Vec::new();
        for (id, values) in overrides {
            let Some(action) = Action::from_id(&id) else {
                return Err(diagnostic(format_args!(
                    "unknown keybinding action `{}`",
                    safe_fragment(&id)
                )));
            };
            if values.len() > MAX_CHORDS_PER_ACTION {
                return Err(diagnostic(format_args!(
                    "keybinding action `{}` has more than {MAX_CHORDS_PER_ACTION} chords",
                    action.id()
                )));
            }
            if action.required() && values.is_empty() {
                return Err(diagnostic(format_args!(
                    "keybinding action `{}` cannot be unbound",
                    action.id()
                )));
            }
            let mut parsed = Vec::with_capacity(values.len());
            for raw in values {
                if raw.chars().count() > MAX_CHORD_CHARS {
                    return Err(diagnostic(format_args!(
                        "keybinding action `{}` contains a chord longer than {MAX_CHORD_CHARS} characters",
                        action.id()
                    )));
                }
                parsed.push(parse_chord(&raw).map_err(|reason| {
                    diagnostic(format_args!(
                        "invalid chord `{}` for `{}`: {reason}",
                        safe_fragment(&raw),
                        action.id()
                    ))
                })?);
            }
            resolved.chords[action.index()] = parsed;
            configured.push(action);
        }
        resolved.yield_defaults_to(&configured);
        resolved.validate_conflicts()?;
        Ok(resolved)
    }

    pub(crate) fn action(&self, key: KeyEvent) -> Option<Action> {
        Action::ALL.into_iter().find(|action| {
            self.chords[action.index()]
                .iter()
                .any(|chord| chord.matches(key))
        })
    }

    pub(crate) fn label(&self, action: Action) -> String {
        let chords = &self.chords[action.index()];
        if chords.is_empty() {
            "Unbound".into()
        } else {
            chords
                .iter()
                .filter(|chord| !chord.label.is_empty())
                .map(|chord| chord.label.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }

    pub(crate) fn help_entries(&self) -> Vec<HelpEntry> {
        Action::ALL
            .into_iter()
            .map(|action| HelpEntry {
                action,
                id: action.id(),
                description: action.description(),
                label: self.label(action),
            })
            .collect()
    }

    /// Drops chords a configured action uses from `RECENT_DEFAULTS` actions still
    /// on their defaults.
    fn yield_defaults_to(&mut self, configured: &[Action]) {
        let claimed: Vec<Chord> = configured
            .iter()
            .flat_map(|action| self.chords[action.index()].clone())
            .collect();
        for action in RECENT_DEFAULTS {
            if configured.contains(&action) {
                continue;
            }
            self.chords[action.index()]
                .retain(|chord| !claimed.iter().any(|taken| taken.overlaps(chord)));
        }
    }

    fn validate_conflicts(&self) -> Result<(), String> {
        for action in Action::ALL {
            let chords = &self.chords[action.index()];
            for (left_index, left) in chords.iter().enumerate() {
                if chords
                    .iter()
                    .skip(left_index + 1)
                    .any(|right| left.overlaps(right))
                {
                    return Err(diagnostic(format_args!(
                        "keybinding action `{}` contains duplicate chords",
                        action.id()
                    )));
                }
            }
        }
        for (left_index, left_action) in Action::ALL.into_iter().enumerate() {
            for right_action in Action::ALL.into_iter().skip(left_index + 1) {
                if self.chords[left_action.index()].iter().any(|left| {
                    self.chords[right_action.index()]
                        .iter()
                        .any(|right| left.overlaps(right))
                }) {
                    return Err(diagnostic(format_args!(
                        "keybinding actions `{}` and `{}` have conflicting chords",
                        left_action.id(),
                        right_action.id()
                    )));
                }
            }
        }
        Ok(())
    }
}

fn parse_chord(raw: &str) -> Result<Chord, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("chord is empty");
    }
    let normalized = trimmed.to_ascii_lowercase();
    let parts = split_chord(&normalized)?;
    let (key_name, modifier_names) = parts.split_last().ok_or("chord does not contain a key")?;
    let mut modifiers = KeyModifiers::NONE;
    let mut seen = HashSet::new();
    for name in modifier_names {
        let modifier = match name.as_str() {
            "ctrl" | "control" => KeyModifiers::CONTROL,
            "alt" | "option" => KeyModifiers::ALT,
            "shift" => KeyModifiers::SHIFT,
            _ => return Err("only Ctrl, Alt, and Shift modifiers are supported"),
        };
        if !seen.insert(modifier.bits()) {
            return Err("a modifier is repeated");
        }
        modifiers.insert(modifier);
    }

    let code = parse_key(key_name)?;
    validate_chord(&code, modifiers)?;
    let label = format_label(&code, modifiers);
    Ok(Chord::exact(code, modifiers, &label))
}

fn split_chord(normalized: &str) -> Result<Vec<String>, &'static str> {
    if normalized.contains('+') {
        if let Some(prefix) = normalized.strip_suffix("++") {
            let mut parts = split_separated_modifiers(prefix.trim_end_matches('+'), '+')?;
            parts.push("+".into());
            return Ok(parts);
        }
        let parts = normalized
            .split('+')
            .map(str::trim)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if parts.iter().any(String::is_empty) {
            return Err("chord contains an empty component");
        }
        return Ok(parts);
    }
    if normalized.contains('-') {
        return split_separated_modifiers(normalized, '-');
    }

    // Accept the compact spellings used by existing Wisp help, such as
    // `CtrlJ`, `AltEnter`, and `CtrlShiftUp`.
    let mut rest = normalized;
    let mut parts = Vec::new();
    loop {
        let prefix = ["control", "ctrl", "option", "shift", "alt"]
            .into_iter()
            .find(|prefix| rest.starts_with(prefix) && rest.len() > prefix.len());
        let Some(prefix) = prefix else { break };
        parts.push(prefix.to_owned());
        rest = &rest[prefix.len()..];
    }
    if rest.is_empty() {
        return Err("chord does not contain a key");
    }
    parts.push(rest.to_owned());
    Ok(parts)
}

fn split_separated_modifiers(
    normalized: &str,
    separator: char,
) -> Result<Vec<String>, &'static str> {
    let parts = normalized
        .split(separator)
        .map(str::trim)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if parts.iter().any(String::is_empty) {
        return Err("chord contains an empty component");
    }
    Ok(parts)
}

fn parse_key(name: &str) -> Result<KeyCode, &'static str> {
    let code = match name {
        "enter" | "return" => KeyCode::Enter,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdown" | "pgdn" => KeyCode::PageDown,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "space" => KeyCode::Char(' '),
        "plus" => KeyCode::Char('+'),
        "minus" => KeyCode::Char('-'),
        function
            if function.strip_prefix('f').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            }) =>
        {
            let number = function[1..]
                .parse::<u8>()
                .map_err(|_| "function key must be F1 through F12")?;
            if !(1..=12).contains(&number) {
                return Err("function key must be F1 through F12");
            }
            KeyCode::F(number)
        }
        character if character.len() == 1 && character.is_ascii() => {
            KeyCode::Char(character.as_bytes()[0] as char)
        }
        _ => return Err("key must be a supported named key or ASCII character"),
    };
    Ok(code)
}

fn validate_chord(code: &KeyCode, modifiers: KeyModifiers) -> Result<(), &'static str> {
    let key = KeyEvent::new(*code, modifiers);
    if crate::clipboard::ClipboardAction::for_key(key).is_some()
        && !matches!(code, KeyCode::Char(character) if character.eq_ignore_ascii_case(&'c'))
    {
        return Err("copy, cut, and paste keys are reserved for the composer");
    }
    if crate::prompt_editor::is_extended_edit_key(key) {
        return Err(
            "selection, word/line editing, and undo/redo keys are reserved for the composer",
        );
    }
    let control = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    match code {
        KeyCode::Esc => Err("Escape is reserved for recovery"),
        KeyCode::Char(character)
            if matches!(character.to_ascii_lowercase(), 'c' | 'g') && control =>
        {
            Err("Ctrl+C and Ctrl+G are reserved for recovery and help")
        }
        KeyCode::Char(character)
            if matches!(character.to_ascii_lowercase(), 'a' | 'e') && control =>
        {
            Err("Ctrl+A and Ctrl+E are reserved for editor navigation")
        }
        KeyCode::Char(_) if !control && !alt => {
            Err("printable keys require Ctrl or Alt so typing remains available")
        }
        KeyCode::Up
        | KeyCode::Down
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
            if modifiers.is_empty() =>
        {
            Err("unmodified editor navigation keys are reserved")
        }
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Backspace | KeyCode::Delete => {
            Err("editor editing keys are reserved")
        }
        _ => Ok(()),
    }
}

fn format_label(code: &KeyCode, modifiers: KeyModifiers) -> String {
    let mut parts = Vec::new();
    if modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("Ctrl".into());
    }
    if modifiers.contains(KeyModifiers::ALT) {
        parts.push("Alt".into());
    }
    if modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("Shift".into());
    }
    parts.push(match code {
        KeyCode::Enter => "Enter".into(),
        KeyCode::PageUp => "PgUp".into(),
        KeyCode::PageDown => "PgDn".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::Up => "Up".into(),
        KeyCode::Down => "Down".into(),
        KeyCode::Left => "Left".into(),
        KeyCode::Right => "Right".into(),
        KeyCode::F(number) => format!("F{number}"),
        KeyCode::Char(' ') => "Space".into(),
        KeyCode::Char(character) => character.to_ascii_uppercase().to_string(),
        _ => unreachable!("validation only permits supported key codes"),
    });
    parts.join("+")
}

fn same_code(left: &KeyCode, right: &KeyCode) -> bool {
    match (left, right) {
        (KeyCode::Char(left), KeyCode::Char(right)) if left.is_ascii() && right.is_ascii() => {
            left.eq_ignore_ascii_case(right)
        }
        _ => left == right,
    }
}

fn safe_fragment(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                '\u{fffd}'
            } else {
                character
            }
        })
        .take(80)
        .collect()
}

fn diagnostic(arguments: std::fmt::Arguments<'_>) -> String {
    arguments
        .to_string()
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '\u{fffd}'
            } else {
                character
            }
        })
        .take(MAX_DIAGNOSTIC_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn defaults_match_existing_actions_and_labels() {
        let bindings = Bindings::default();
        let expected = [
            (Action::Submit, KeyCode::Enter, KeyModifiers::NONE, "Enter"),
            (
                Action::AlternateSubmit,
                KeyCode::Enter,
                KeyModifiers::ALT,
                "Alt+Enter",
            ),
            (
                Action::RestoreQueue,
                KeyCode::Up,
                KeyModifiers::ALT,
                "Alt+Up",
            ),
            (
                Action::History,
                KeyCode::Char('r'),
                KeyModifiers::CONTROL,
                "Ctrl+R",
            ),
            (
                Action::SessionTree,
                KeyCode::Char('t'),
                KeyModifiers::CONTROL,
                "Ctrl+T",
            ),
            (
                Action::ExternalEditor,
                KeyCode::Char('o'),
                KeyModifiers::CONTROL,
                "Ctrl+O",
            ),
            (Action::Browse, KeyCode::F(6), KeyModifiers::NONE, "F6"),
            (Action::PageUp, KeyCode::PageUp, KeyModifiers::NONE, "PgUp"),
            (
                Action::PageDown,
                KeyCode::PageDown,
                KeyModifiers::NONE,
                "PgDn",
            ),
        ];
        for (action, code, modifiers, label) in expected {
            assert_eq!(bindings.action(key(code, modifiers)), Some(action));
            assert_eq!(bindings.label(action), label);
        }
        assert_eq!(bindings.label(Action::Newline), "Shift+Enter / Ctrl+J");
        assert_eq!(bindings.label(Action::ToggleTheme), "Unbound");
    }

    #[test]
    fn default_control_aliases_preserve_current_modifier_matching() {
        let bindings = Bindings::default();
        assert_eq!(
            bindings.action(key(
                KeyCode::Char('J'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(Action::Newline)
        );
        assert_eq!(
            bindings.action(key(
                KeyCode::Home,
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            Some(Action::Home)
        );
        assert_eq!(
            bindings.action(key(
                KeyCode::Char('r'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            None
        );
        assert_eq!(
            bindings.action(key(
                KeyCode::Char('t'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            None
        );
    }

    #[test]
    fn default_enter_aliases_preserve_editor_modifier_behavior() {
        let bindings = Bindings::default();
        assert_eq!(
            bindings.action(key(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(Action::Submit)
        );
        for modifiers in [
            KeyModifiers::SHIFT | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT,
        ] {
            assert_eq!(
                bindings.action(key(KeyCode::Enter, modifiers)),
                Some(Action::Newline)
            );
        }
        assert_eq!(bindings.label(Action::Submit), "Enter");
        assert_eq!(bindings.label(Action::Newline), "Shift+Enter / Ctrl+J");
    }

    #[test]
    fn overrides_replace_defaults_and_missing_actions_inherit() {
        let bindings = Bindings::from_json(
            r#"{
                "prompt.submit": ["Ctrl+Enter"],
                "prompt.newline": ["ShiftEnter", "CtrlJ"],
                "history.open": ["Ctrl-R", "F4"],
                "theme.toggle": []
            }"#,
        )
        .unwrap();
        assert_eq!(
            bindings.action(key(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            bindings.action(key(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(Action::Submit)
        );
        assert_eq!(
            bindings.action(key(KeyCode::F(4), KeyModifiers::NONE)),
            Some(Action::History)
        );
        assert_eq!(bindings.label(Action::History), "Ctrl+R / F4");
        assert_eq!(bindings.label(Action::ToggleTheme), "Unbound");
        assert_eq!(
            bindings.action(key(KeyCode::F(6), KeyModifiers::NONE)),
            Some(Action::Browse)
        );
    }

    #[test]
    fn custom_chords_match_exact_modifiers() {
        let bindings =
            Bindings::from_json(r#"{"prompt.submit":["Ctrl+Enter"],"prompt.newline":["Ctrl+J"]}"#)
                .unwrap();
        assert_eq!(
            bindings.action(key(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            None
        );
        assert_eq!(
            bindings.action(key(
                KeyCode::Char('j'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            None
        );
    }

    #[test]
    fn custom_overrides_remove_hidden_default_enter_aliases() {
        let bindings =
            Bindings::from_json(r#"{"prompt.submit":["F2"],"prompt.newline":["F3"]}"#).unwrap();
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
            KeyModifiers::SHIFT | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT,
        ] {
            assert_eq!(bindings.action(key(KeyCode::Enter, modifiers)), None);
        }
        assert_eq!(
            bindings.action(key(KeyCode::Enter, KeyModifiers::ALT)),
            Some(Action::AlternateSubmit)
        );
        assert_eq!(
            bindings.action(key(KeyCode::F(2), KeyModifiers::NONE)),
            Some(Action::Submit)
        );
        assert_eq!(
            bindings.action(key(KeyCode::F(3), KeyModifiers::NONE)),
            Some(Action::Newline)
        );
    }

    #[test]
    fn accepts_named_keys_aliases_and_canonicalizes_labels() {
        let bindings = Bindings::from_json(
            r#"{
                "prompt.submit":["control+return"],
                "prompt.newline":["option+space"],
                "history.open":["CtrlShiftF4"],
                "transcript.page_up":["alt+pageup"],
                "transcript.page_down":["AltPgDown"]
            }"#,
        )
        .unwrap();
        assert_eq!(bindings.label(Action::Submit), "Ctrl+Enter");
        assert_eq!(bindings.label(Action::Newline), "Alt+Space");
        assert_eq!(bindings.label(Action::History), "Ctrl+Shift+F4");
        assert_eq!(bindings.label(Action::PageUp), "Alt+PgUp");
        assert_eq!(bindings.label(Action::PageDown), "Alt+PgDn");

        let punctuation =
            Bindings::from_json(r#"{"prompt.submit":["Alt++"],"prompt.newline":["Alt+-"]}"#)
                .unwrap();
        assert_eq!(punctuation.label(Action::Submit), "Alt++");
        assert_eq!(punctuation.label(Action::Newline), "Alt+-");

        let letter_f =
            Bindings::from_json(r#"{"prompt.submit":["Ctrl+F"],"prompt.newline":["Alt+Q"]}"#)
                .unwrap();
        assert_eq!(
            letter_f.action(key(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            Some(Action::Submit)
        );
        assert_eq!(
            letter_f.action(key(KeyCode::Char('Q'), KeyModifiers::ALT)),
            Some(Action::Newline)
        );
        assert_eq!(letter_f.label(Action::Submit), "Ctrl+F");
        assert_eq!(letter_f.label(Action::Newline), "Alt+Q");
    }

    #[test]
    fn rejects_unbinding_required_actions_but_allows_optional_actions() {
        assert!(
            Bindings::from_json(r#"{"prompt.submit":[]}"#)
                .unwrap_err()
                .contains("cannot be unbound")
        );
        assert!(
            Bindings::from_json(r#"{"prompt.newline":[]}"#)
                .unwrap_err()
                .contains("cannot be unbound")
        );
        assert!(Bindings::from_json(r#"{"queue.restore":[]}"#).is_ok());
    }

    #[test]
    fn rejects_reserved_and_typing_keys() {
        for chord in [
            "Esc",
            "Ctrl+C",
            "Ctrl+Shift+G",
            "Ctrl+Alt+A",
            "Ctrl+E",
            "x",
            "Shift+X",
            "Up",
            "Backspace",
            "Tab",
            "Ctrl+Tab",
            "Ctrl+Shift+BackTab",
            "Alt+Backspace",
            "Shift+Delete",
            "Ctrl+Z",
            "Ctrl+Y",
            "Ctrl+Shift+Z",
        ] {
            let json = format!(r#"{{"theme.toggle":["{chord}"],"prompt.newline":["Ctrl+J"]}}"#);
            assert!(Bindings::from_json(&json).is_err(), "accepted {chord}");
        }
        assert!(
            Bindings::from_json(r#"{"theme.toggle":["Alt+X"],"prompt.newline":["Ctrl+J"]}"#)
                .is_ok()
        );
    }

    #[test]
    fn ctrl_b_backgrounds_ctrl_p_panel() {
        let ctrl = |letter| key(KeyCode::Char(letter), KeyModifiers::CONTROL);
        let defaults = Bindings::default();
        assert_eq!(defaults.action(ctrl('b')), Some(Action::BackgroundCommand));
        assert_eq!(defaults.action(ctrl('p')), Some(Action::TogglePanel));

        // A configuration that used Ctrl+P before it was the panel's default keeps it.
        let configured = Bindings::from_json(r#"{"history.open":["Ctrl+P"]}"#).unwrap();
        assert_eq!(configured.action(ctrl('p')), Some(Action::History));
        assert_eq!(
            configured.action(ctrl('b')),
            Some(Action::BackgroundCommand)
        );
    }

    #[test]
    fn rejects_exact_and_control_alias_conflicts() {
        let exact = Bindings::from_json(
            r#"{"history.open":["F4"],"theme.toggle":["F4"],"prompt.newline":["Ctrl+J"]}"#,
        )
        .unwrap_err();
        assert!(exact.contains("history.open"));
        assert!(exact.contains("theme.toggle"));

        let alias =
            Bindings::from_json(r#"{"theme.toggle":["Ctrl+Alt+Up"],"prompt.newline":["Ctrl+J"]}"#)
                .unwrap_err();
        assert!(alias.contains("theme.toggle"));
        assert!(alias.contains("transcript.line_up"));

        let duplicate =
            Bindings::from_json(r#"{"history.open":["F4","f4"],"prompt.newline":["Ctrl+J"]}"#)
                .unwrap_err();
        assert!(duplicate.contains("duplicate"));
        assert!(duplicate.contains("history.open"));

        let submit_alias =
            Bindings::from_json(r#"{"prompt.alternate_submit":["Ctrl+Enter"]}"#).unwrap_err();
        assert!(submit_alias.contains("prompt.submit"));
        assert!(submit_alias.contains("prompt.alternate_submit"));

        let newline_alias =
            Bindings::from_json(r#"{"theme.toggle":["Ctrl+Shift+Enter"]}"#).unwrap_err();
        assert!(newline_alias.contains("prompt.newline"));
        assert!(newline_alias.contains("theme.toggle"));

        assert!(
            Bindings::from_json(
                r#"{"prompt.submit":["F2"],"prompt.alternate_submit":["Ctrl+Enter"]}"#
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_unknown_ids_wrong_shapes_and_malformed_chords() {
        for json in [
            "[]",
            r#"{"unknown.action":["F4"]}"#,
            r#"{"history.open":"F4"}"#,
            r#"{"history.open":[4]}"#,
            r#"{"history.open":["Ctrl++R"]}"#,
            r#"{"history.open":["Super+R"]}"#,
            r#"{"history.open":["F13"]}"#,
            r#"{"history.open":["Ctrl+Ctrl+R"]}"#,
            r#"{"history.open":["F3"],"history.open":["F4"]}"#,
        ] {
            assert!(Bindings::from_json(json).is_err(), "accepted {json}");
        }
    }

    #[test]
    fn enforces_configuration_chord_and_diagnostic_bounds() {
        let oversized = " ".repeat(MAX_CONFIG_BYTES + 1);
        assert!(
            Bindings::from_json(&oversized)
                .unwrap_err()
                .contains("bytes")
        );

        let too_many = (0..=MAX_CHORDS_PER_ACTION)
            .map(|index| format!(r#""Alt+{index}""#))
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            Bindings::from_json(&format!(r#"{{"theme.toggle":[{too_many}]}}"#))
                .unwrap_err()
                .contains("more than")
        );

        let long = "x".repeat(MAX_CHORD_CHARS + 1);
        assert!(
            Bindings::from_json(&format!(r#"{{"theme.toggle":["Alt+{long}"]}}"#))
                .unwrap_err()
                .contains("longer")
        );

        let unsafe_id = format!("{}\u{1b}[2J", "x".repeat(600));
        let error = Bindings::from_json(&format!(r#"{{"{unsafe_id}":[]}}"#)).unwrap_err();
        assert!(error.chars().count() <= MAX_DIAGNOSTIC_CHARS);
        assert!(!error.contains('\u{1b}'));

        let too_many_entries = (0..=MAX_CONFIG_ENTRIES)
            .map(|index| format!(r#""unknown.{index}":[]"#))
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            Bindings::from_json(&format!("{{{too_many_entries}}}"))
                .unwrap_err()
                .contains("entries")
        );
    }

    #[test]
    fn help_entries_are_stable_and_include_unbound_actions() {
        let bindings = Bindings::from_json(r#"{"theme.toggle":[]}"#).unwrap();
        let entries = bindings.help_entries();
        assert_eq!(entries.len(), Action::ALL.len());
        assert_eq!(entries[0].id, "prompt.submit");
        assert_eq!(entries[0].label, "Enter");
        assert_eq!(entries[5].action, Action::ToggleTheme);
        assert_eq!(entries[5].label, "Unbound");
        assert!(!entries[5].description.is_empty());
    }

    #[test]
    fn copy_last_response_defaults_to_alt_y_and_yields_to_user_overrides() {
        let bindings = Bindings::default();
        assert_eq!(
            bindings.action(key(KeyCode::Char('y'), KeyModifiers::ALT)),
            Some(Action::CopyLastResponse)
        );
        assert_eq!(bindings.label(Action::CopyLastResponse), "Alt+Y");

        let overridden = Bindings::from_json(r#"{"theme.toggle":["Alt+Y"]}"#).unwrap();
        assert_eq!(
            overridden.action(key(KeyCode::Char('y'), KeyModifiers::ALT)),
            Some(Action::ToggleTheme)
        );
        assert_eq!(overridden.label(Action::CopyLastResponse), "Unbound");
    }

    #[test]
    fn turn_diff_defaults_to_alt_g_and_yields_to_user_overrides() {
        let bindings = Bindings::default();
        assert_eq!(
            bindings.action(key(KeyCode::Char('g'), KeyModifiers::ALT)),
            Some(Action::TurnDiff)
        );
        assert_eq!(bindings.label(Action::TurnDiff), "Alt+G");

        let overridden = Bindings::from_json(r#"{"theme.toggle":["Alt+G"]}"#).unwrap();
        assert_eq!(
            overridden.action(key(KeyCode::Char('g'), KeyModifiers::ALT)),
            Some(Action::ToggleTheme)
        );
        assert_eq!(overridden.label(Action::TurnDiff), "Unbound");
    }
}
