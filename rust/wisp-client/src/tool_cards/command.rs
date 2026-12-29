//! Conservative shell summaries for display. These never grant permission to run a command.

use super::{ActionKind, ToolCallInput};

#[derive(Clone, Copy)]
enum Label {
    PythonTests,
    PythonChecks,
    RustTests,
    RustBuild,
    RustLint,
    NpmTest,
    NpmCheck,
    BrowserTests,
    RustChecks,
    RustFormatCheck,
    RustFormat,
    PythonFormat,
    PythonFixes,
    GitDiffCheck,
    NpmBuild,
}

/// One bounded set of labels per invocation, even for a chain of repeated checks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandSummary {
    labels: u16,
    pub(super) kind: ActionKind,
}

impl CommandSummary {
    pub(super) fn label(self) -> String {
        use Label::*;
        [
            (PythonTests, "Python tests"),
            (PythonChecks, "Python quality checks"),
            (RustTests, "Rust tests"),
            (RustBuild, "Rust build"),
            (RustLint, "Rust lint checks"),
            (NpmTest, "npm test"),
            (NpmCheck, "npm run check"),
            (BrowserTests, "Browser tests"),
            (RustChecks, "Rust checks"),
            (RustFormatCheck, "Rust format check"),
            (RustFormat, "Rust formatting"),
            (PythonFormat, "Python formatting"),
            (PythonFixes, "Python lint fixes"),
            (GitDiffCheck, "Git diff check"),
            (NpmBuild, "npm run build"),
        ]
        .into_iter()
        .filter_map(|(label, text)| (self.labels & (1 << label as u8) != 0).then_some(text))
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

pub(super) fn command_summary(input: &ToolCallInput) -> Option<CommandSummary> {
    if input.name != "bash" {
        return None;
    }
    summarize_command(input.arguments.get("command")?.as_str()?)
}

pub(super) fn summarize_command(command: &str) -> Option<CommandSummary> {
    // The live and history projections may have clipped the command before it reached
    // the card. A hidden suffix could change both the operation and its category.
    if command.ends_with('…')
        || command.contains([
            ';', '|', '`', '$', '\n', '\r', '>', '<', '\'', '"', '\\', '#', '(', ')',
        ])
    {
        return None;
    }
    let mut summary: Option<CommandSummary> = None;
    for part in command.split("&&") {
        if part.contains('&') {
            return None;
        }
        let words = part.split_ascii_whitespace().collect::<Vec<_>>();
        if matches!(words.as_slice(), ["cd", _]) {
            continue;
        }
        let words = words.strip_prefix(&["uv", "run"]).unwrap_or(&words);
        let (label, kind) = classify(words)?;
        let summary = summary.get_or_insert(CommandSummary { labels: 0, kind });
        summary.labels |= 1 << label as u8;
        // A chain is one action. Mixed build/format/check chains retain each label
        // in the activity indicator but have no single specific summary category.
        if summary.kind != kind {
            summary.kind = match (summary.kind, kind) {
                (ActionKind::Test, ActionKind::Check) | (ActionKind::Check, ActionKind::Test) => {
                    ActionKind::Check
                }
                _ => ActionKind::Command,
            };
        }
    }
    summary
}

fn classify(words: &[&str]) -> Option<(Label, ActionKind)> {
    use ActionKind::{Build, Check, Format, Test};
    use Label::*;
    // Cargo and npm forward arguments after `--` to the test runner. Listing
    // tests or inspecting a configuration can exit zero without running checks.
    if words.iter().any(|word| {
        matches!(
            *word,
            "--help"
                | "-h"
                | "--version"
                | "-V"
                | "--list"
                | "--listTests"
                | "--show-files"
                | "--show-settings"
                | "--collect-only"
                | "--collectonly"
                | "--co"
                | "--markers"
                | "--fixtures"
                | "--funcargs"
                | "--fixtures-per-test"
                | "--setup-only"
                | "--setuponly"
                | "--setup-plan"
                | "--setupplan"
        )
    }) {
        return None;
    }
    let options = words.split(|word| *word == "--").next()?;
    Some(match words {
        // Cache inspection bypasses pytest collection. An optional npm
        // script may be absent, in which case npm still exits successfully.
        ["pytest", ..]
            if options
                .iter()
                .any(|arg| arg.split('=').next() == Some("--cache-show")) =>
        {
            return None;
        }
        ["npm", ..]
            if options
                .iter()
                .any(|arg| arg.split('=').next() == Some("--if-present")) =>
        {
            return None;
        }
        ["pytest", ..] => (PythonTests, Test),
        // Ruff can explicitly report success even when lint violations remain.
        ["ruff", "check", ..]
            if options.iter().any(|arg| {
                *arg == "--exit-zero"
                    || arg
                        .strip_prefix('-')
                        .is_some_and(|flags| !flags.starts_with('-') && flags.contains('e'))
            }) =>
        {
            return None;
        }
        ["ruff", "check", ..]
            if options
                .iter()
                .any(|arg| matches!(*arg, "--fix" | "--fix-only" | "--add-noqa")) =>
        {
            (PythonFixes, Format)
        }
        ["ruff", "check", ..] | ["mypy", ..] => (PythonChecks, Check),
        ["ruff", "format", ..] if options.contains(&"--check") || options.contains(&"--diff") => {
            (PythonChecks, Check)
        }
        ["ruff", "format", ..] => (PythonFormat, Format),
        ["cargo", "test", ..] if !options.contains(&"--no-run") => (RustTests, Test),
        ["cargo", "build", ..] => (RustBuild, Build),
        ["cargo", "clippy", ..] if !options.contains(&"--fix") => (RustLint, Check),
        ["npm", "test", ..] => (NpmTest, Test),
        ["npm", "run", "check", ..] => (NpmCheck, Check),
        ["npm", "run", "test:browser", ..] | ["npx", "playwright", "test", ..] => {
            (BrowserTests, Test)
        }
        ["cargo", "check", ..] => (RustChecks, Check),
        ["cargo", "fmt", ..] if words.contains(&"--check") => (RustFormatCheck, Check),
        ["cargo", "fmt", ..] => (RustFormat, Format),
        ["git", "diff", ..] if options.contains(&"--check") => (GitDiffCheck, Check),
        ["npm", "run", "build", ..] => (NpmBuild, Build),
        _ => return None,
    })
}
