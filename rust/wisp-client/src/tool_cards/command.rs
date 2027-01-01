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
    pub fn shares_check_family(self, other: Self) -> bool {
        self.labels & other.labels != 0
    }

    /// Return whether `exit_code` represents ordinary check/test findings for
    /// this command rather than a runner usage error, internal error, or crash.
    pub fn is_finding_exit(self, exit_code: i32) -> bool {
        use Label::*;
        if exit_code == 1 {
            return true;
        }
        // Cargo exits 101 on test failures, clippy lints, and compilation checks;
        // Python/JS runners and `cargo fmt --check` use 1 for findings and other
        // non-zero codes (e.g. pytest 2/3/4/5, ruff/mypy/ty 2, ty 101) for errors.
        let cargo_101_mask =
            (1 << RustTests as u8) | (1 << RustLint as u8) | (1 << RustChecks as u8);
        exit_code == 101 && self.labels != 0 && (self.labels & !cargo_101_mask) == 0
    }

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

/// Return whether a later verification command `current` covers at least the
/// same check runner, scope flags, and target paths as `earlier` (so a pass on
/// `current` genuinely resolves `earlier`).
///
/// Fails closed whenever either command carries unmodeled flags (such as
/// `--select`, `--ignore`, `--features`, `-k`, `-m`, `-p`, or `-- ...`), when
/// independent Cargo scope flags (`--workspace`, `--all-targets`,
/// `--all-features`) do not cover the earlier run, when a path-based runner
/// omits targets (since default paths are config-dependent), or when target
/// paths contain parent traversal (`..`) or absolute prefixes.
pub(super) fn command_supersedes(current: &str, earlier: &str) -> bool {
    let (Some(curr_runner), Some(prev_runner)) = (
        single_check_invocation(current),
        single_check_invocation(earlier),
    ) else {
        return false;
    };
    if curr_runner.runner != prev_runner.runner {
        return false;
    }
    if curr_runner.has_unmodeled_flag || prev_runner.has_unmodeled_flag {
        return false;
    }
    if (prev_runner.workspace_all && !curr_runner.workspace_all)
        || (prev_runner.all_targets && !curr_runner.all_targets)
        || (prev_runner.all_features && !curr_runner.all_features)
    {
        return false;
    }
    if curr_runner.targets.is_empty() {
        // Only `cargo test` positional args are pure test-name filters rather than
        // config-dependent default path sets (e.g. pytest `testpaths`).
        return prev_runner.targets.is_empty() || curr_runner.runner == "cargo_test";
    }
    if prev_runner.targets.is_empty() {
        return false;
    }
    prev_runner.targets.iter().all(|prev_target| {
        curr_runner
            .targets
            .iter()
            .any(|curr_target| scope_covers(curr_target, prev_target))
    })
}

struct CheckInvocation<'a> {
    runner: &'static str,
    targets: Vec<&'a str>,
    has_unmodeled_flag: bool,
    workspace_all: bool,
    all_targets: bool,
    all_features: bool,
}

fn is_safe_relative_scope(raw: &str) -> bool {
    let path_part = raw.split("::").next().unwrap_or("");
    if path_part.is_empty() || path_part.starts_with('/') || path_part.contains('\\') {
        return false;
    }
    if path_part == "." {
        return true;
    }
    let trimmed = path_part.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    !trimmed
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
}

fn scope_covers(broader: &str, narrower: &str) -> bool {
    if !is_safe_relative_scope(broader) || !is_safe_relative_scope(narrower) {
        return false;
    }
    let broader = broader.trim_start_matches("./").trim_end_matches('/');
    let narrower = narrower.trim_start_matches("./").trim_end_matches('/');
    if broader == "." || broader == narrower {
        return true;
    }
    narrower
        .strip_prefix(broader)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with("::"))
}

fn single_check_invocation(command: &str) -> Option<CheckInvocation<'_>> {
    if command.ends_with('…')
        || command.contains([
            ';', '|', '&', '`', '$', '\n', '\r', '>', '<', '\'', '"', '\\', '#', '(', ')',
        ])
    {
        return None;
    }
    let words = command.split_ascii_whitespace().collect::<Vec<_>>();
    let words = strip_uv_prefix(&words);
    let first = normalize_venv_tool(words.first()?);
    let rest = &words[1..];
    let (runner, args): (&'static str, &[&str]) = match (first, rest) {
        ("ty", ["check", tail @ ..]) => ("ty_check", tail),
        ("ruff", ["check", tail @ ..]) => ("ruff_check", tail),
        ("ruff", ["format", tail @ ..])
            if tail.contains(&"--check") || tail.contains(&"--diff") =>
        {
            ("ruff_format_check", tail)
        }
        ("mypy", tail) => ("mypy", tail),
        ("pytest", tail) => ("pytest", tail),
        ("cargo", ["test", tail @ ..]) => ("cargo_test", tail),
        ("cargo", ["clippy", tail @ ..]) => ("cargo_clippy", tail),
        ("cargo", ["check", tail @ ..]) => ("cargo_check", tail),
        ("cargo", ["fmt", tail @ ..]) if tail.contains(&"--check") => ("cargo_fmt_check", tail),
        ("npm", ["test", tail @ ..]) => ("npm_test", tail),
        ("npm", ["run", "check", tail @ ..]) => ("npm_check", tail),
        _ => return None,
    };
    let mut targets = Vec::new();
    let mut has_unmodeled_flag = false;
    let mut workspace_all = false;
    let mut all_targets = false;
    let mut all_features = false;
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if *arg == "--" {
            // Extra runner arguments after `--` (e.g. `-- --skip foo` or `-D warnings`)
            // can change check semantics; only exact repeats may supersede them.
            has_unmodeled_flag = true;
            break;
        }
        if matches!(*arg, "--all" | "--workspace") {
            workspace_all = true;
            continue;
        }
        if *arg == "--all-targets" {
            all_targets = true;
            continue;
        }
        if *arg == "--all-features" {
            all_features = true;
            continue;
        }
        if matches!(*arg, "--output-format" | "--tb" | "--color" | "--maxfail") {
            skip_next = true;
            continue;
        }
        if matches!(
            *arg,
            "-q" | "-qq"
                | "-v"
                | "-vv"
                | "-s"
                | "-x"
                | "--quiet"
                | "--verbose"
                | "--disable-warnings"
                | "--no-header"
                | "--offline"
                | "--locked"
                | "--frozen"
                | "--check"
                | "--diff"
        ) || arg.starts_with("--output-format=")
            || arg.starts_with("--tb=")
            || arg.starts_with("--color=")
            || arg.starts_with("-r")
        {
            continue;
        }
        if arg.starts_with('-') {
            // Fail closed on any filter, rule-selection, feature, warning, or unknown flag
            // (`-k`, `-m`, `-W`, `--features`, `--ignore`, `--select`, `--lf`, `--doc`, `-p`, etc.).
            has_unmodeled_flag = true;
            continue;
        }
        targets.push(*arg);
    }
    Some(CheckInvocation {
        runner,
        targets,
        has_unmodeled_flag,
        workspace_all,
        all_targets,
        all_features,
    })
}

fn strip_uv_prefix<'a, 'b>(words: &'b [&'a str]) -> &'b [&'a str] {
    let Some(mut rest) = words.strip_prefix(&["uv", "run"]) else {
        return words;
    };
    while let Some((first, tail)) = rest.split_first() {
        if matches!(*first, "--no-sync" | "--offline" | "--frozen" | "--locked") {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn normalize_venv_tool(word: &str) -> &str {
    word.strip_prefix(".venv/bin/")
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .unwrap_or(word)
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
        let words = strip_uv_prefix(&words);
        let first = words.first().map(|word| normalize_venv_tool(word));
        let owned_words: Vec<&str>;
        let words = match (first, words.first()) {
            (Some(norm), Some(orig)) if norm != *orig => {
                let mut rebuilt = Vec::with_capacity(words.len());
                rebuilt.push(norm);
                rebuilt.extend_from_slice(&words[1..]);
                owned_words = rebuilt;
                owned_words.as_slice()
            }
            _ => words,
        };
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
        ["ty", "check", ..] if !options.contains(&"--exit-zero") => (PythonChecks, Check),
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
