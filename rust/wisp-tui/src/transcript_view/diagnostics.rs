const MAX_LINES: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Context,
    Error,
    Cause,
}

struct Diagnostic<'a> {
    priority: Priority,
    line: &'a str,
    location: Option<&'a str>,
}

/// Select the most useful lines from retained command output, newest first among peers.
/// Keep the last nonempty line as a fallback for unfamiliar diagnostic formats.
pub(super) fn diagnostic_lines(text: &str) -> Vec<&str> {
    let mut selected = Vec::with_capacity(MAX_LINES);
    let mut last = None;
    let mut traceback_frame = None;
    let mut lines = text.lines().peekable();
    while let Some(raw_line) = lines.next() {
        let line = raw_line.trim();
        if line.is_empty() {
            traceback_frame = None;
            continue;
        }
        last = Some(line);

        if line.starts_with("Traceback (most recent call last):") {
            traceback_frame = None;
        } else if line.starts_with("File \"") && line.contains(", line ") {
            traceback_frame = Some(line);
        } else if is_python_exception(
            line,
            traceback_frame.is_some() && !raw_line.starts_with(char::is_whitespace),
        ) {
            select(&mut selected, Priority::Cause, line, traceback_frame.take());
        } else if line.starts_with("assertion failed")
            || line.starts_with("assertion `")
            || line.starts_with("Assertion failed")
        {
            select(&mut selected, Priority::Cause, line, None);
        } else if let Some(detail) = line
            .strip_prefix('E')
            .filter(|detail| detail.starts_with(char::is_whitespace))
        {
            // Pytest marks assertion details with E and follow-up explanations with E +.
            let priority = if detail.trim_start().starts_with('+') {
                Priority::Context
            } else {
                Priority::Cause
            };
            select(&mut selected, priority, line, None);
        } else if is_error(line) {
            // Keep a compiler location next to its own error when ranking and clipping.
            let location = lines
                .peek()
                .map(|next| next.trim())
                .filter(|next| next.starts_with("--> "));
            select(&mut selected, Priority::Error, line, location);
        }
    }

    if selected.is_empty() {
        return last.into_iter().collect();
    }
    selected
        .into_iter()
        .flat_map(|entry| std::iter::once(entry.line).chain(entry.location))
        .take(MAX_LINES)
        .collect()
}

fn select<'a>(
    selected: &mut Vec<Diagnostic<'a>>,
    priority: Priority,
    line: &'a str,
    location: Option<&'a str>,
) {
    let index = selected.partition_point(|entry| entry.priority > priority);
    if index >= MAX_LINES {
        return;
    }
    // Repeated compiler errors can have different source locations.
    selected.retain(|entry| entry.line != line);
    if selected.len() == MAX_LINES {
        selected.pop();
    }
    selected.insert(
        index,
        Diagnostic {
            priority,
            line,
            location,
        },
    );
}

fn is_python_exception(line: &str, follows_traceback_frame: bool) -> bool {
    let name = line.split_once(':').map_or(line, |(name, _)| name);
    let class = name.rsplit('.').next().unwrap_or(name);
    (class.ends_with("Error")
        || class.ends_with("Exception")
        || matches!(class, "KeyboardInterrupt" | "SystemExit" | "StopIteration")
        || follows_traceback_frame)
        && class.starts_with(|ch: char| ch.is_ascii_uppercase())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
}

fn is_error(line: &str) -> bool {
    if let Some(message) = line.strip_prefix("error: ") {
        // Cargo repeats the result at the end of a build or test run.
        return ![
            "could not compile ",
            "aborting due to ",
            "test failed,",
            "doctest failed,",
        ]
        .iter()
        .any(|prefix| message.starts_with(prefix));
    }
    line.starts_with("error[E")
        || line.starts_with("fatal: ")
        || (line.starts_with("thread '") && line.contains(" panicked at "))
}

#[cfg(test)]
mod tests {
    use super::diagnostic_lines;

    #[test]
    fn rust_compiler_error_keeps_location_above_summary() {
        let output = "Checking example\n\
            error[E0308]: mismatched types\n  --> src/lib.rs:18:5\n\
            error: could not compile `example` (lib) due to 1 previous error";
        assert_eq!(
            diagnostic_lines(output),
            ["error[E0308]: mismatched types", "--> src/lib.rs:18:5"],
        );
    }

    #[test]
    fn compiler_location_stays_with_the_selected_diagnostic() {
        let output = "error[E0001]: first\n --> a.rs:1:1\nerror[E0002]: second\n --> b.rs:2:2";
        let lines = diagnostic_lines(output);
        assert_eq!(&lines[..2], ["error[E0002]: second", "--> b.rs:2:2"]);
        assert!(!lines.contains(&"--> a.rs:1:1"));
    }

    #[test]
    fn rust_test_assertion_precedes_panic_location() {
        let output = "thread 'tests::example' panicked at src/lib.rs:52:9:\n\
            assertion `left == right` failed\n  left: 3\n right: 4\n\
            test result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass `--lib`";
        assert_eq!(
            diagnostic_lines(output),
            [
                "assertion `left == right` failed",
                "thread 'tests::example' panicked at src/lib.rs:52:9:",
            ],
        );
    }

    #[test]
    fn python_exception_keeps_the_innermost_frame() {
        let output = concat!(
            "Traceback (most recent call last):\n",
            "  File \"main.py\", line 9, in <module>\n",
            "    run()\n",
            "  File \"settings.py\", line 17, in run\n",
            "    raise config.InvalidSetting('empty path')\n",
            "config.InvalidSetting: empty path\n",
            "make: *** [start] Error 1\n",
        );
        assert_eq!(
            diagnostic_lines(output),
            [
                "config.InvalidSetting: empty path",
                "File \"settings.py\", line 17, in run",
            ],
        );
    }

    #[test]
    fn pytest_uses_assertion_details_over_its_summary() {
        let output = "    > assert actual == expected\n\
            E       assert None == 1\n\
            E        + where None = get_value()\n\
            FAILED test_example.py::test_value - assert None == 1\n\
            ================= 1 failed in 0.02s =================";
        assert_eq!(
            diagnostic_lines(output),
            [
                "E       assert None == 1",
                "E        + where None = get_value()"
            ],
        );
    }

    #[test]
    fn selection_is_limited_to_three_distinct_lines() {
        let output = "error: first\nerror: second\nerror: third\nerror: fourth\nerror: fourth";
        assert_eq!(
            diagnostic_lines(output),
            ["error: fourth", "error: third", "error: second"],
        );
    }

    #[test]
    fn unrecognized_output_falls_back_to_last_nonempty_line() {
        assert_eq!(
            diagnostic_lines("checking\r\n  last line  \r\n \n"),
            ["last line"]
        );
        assert!(diagnostic_lines(" \n\t").is_empty());
    }
}
