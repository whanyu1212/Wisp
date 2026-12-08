//! Bounded literal and regex scanning for securely opened files, gitignore matching,
//! and descriptor-relative directory walks.

#![forbid(unsafe_code)]

#[cfg(unix)]
pub mod batch;
pub mod gitignore;
#[cfg(unix)]
pub mod project_walk;
#[cfg(unix)]
pub mod walk;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};

use regex::{Regex, RegexBuilder};

const READ_BUFFER_BYTES: usize = 64 * 1024;

/// A precompiled pattern reused across files in one grep call.
#[derive(Clone, Debug)]
pub struct CompiledPattern {
    kind: PatternKind,
}

#[derive(Clone, Debug)]
enum PatternKind {
    /// Case-sensitive literal substring (`str::find`).
    Literal(String),
    /// Case-insensitive ASCII literal. Non-ASCII chunks trigger [`ScanStatus::Fallback`]
    /// so Python's `str.casefold()` handles full Unicode case folding without divergence.
    AsciiCaseInsensitiveLiteral { regex: Regex },
    /// Linear-time Rust regex matched per line, with an optional multiline prefilter.
    Regex {
        line: Regex,
        chunk: Option<Regex>,
        /// True when the pattern contains unescaped `^` or `$`, so the multiline chunk
        /// prefilter is valid only on chunks whose line breaks are `\n` or `\r\n`.
        uses_line_anchors: bool,
        /// True when case-insensitive matching may be active (`ignore_case` or inline `(?i)`).
        case_insensitive: bool,
    },
}

impl CompiledPattern {
    /// Compiles a literal or regex pattern for native scanning.
    ///
    /// # Errors
    ///
    /// Returns [`ScanError::InvalidConfig`] if `pattern` is empty, if `literal && ignore_case`
    /// receives a non-ASCII pattern, or if Rust `regex` cannot compile the expression.
    pub fn compile(pattern: &str, literal: bool, ignore_case: bool) -> Result<Self, ScanError> {
        if pattern.is_empty() {
            return Err(ScanError::InvalidConfig(
                "grep pattern must not be empty".to_owned(),
            ));
        }
        if literal {
            if !ignore_case {
                return Ok(Self {
                    kind: PatternKind::Literal(pattern.to_owned()),
                });
            }
            if !pattern.is_ascii() {
                return Err(ScanError::InvalidConfig(
                    "case-insensitive non-ASCII literal grep uses Python casefold".to_owned(),
                ));
            }
            let escaped = regex::escape(pattern);
            let regex = RegexBuilder::new(&escaped)
                .case_insensitive(true)
                .unicode(false)
                .build()
                .map_err(|error| ScanError::InvalidConfig(error.to_string()))?;
            return Ok(Self {
                kind: PatternKind::AsciiCaseInsensitiveLiteral { regex },
            });
        }

        let line = RegexBuilder::new(pattern)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|error| ScanError::InvalidConfig(error.to_string()))?;
        let (prefilter_safe, uses_line_anchors, has_inline_i) = analyze_pattern(pattern);
        let case_insensitive = ignore_case || has_inline_i;
        let chunk = if prefilter_safe {
            RegexBuilder::new(pattern)
                .case_insensitive(ignore_case)
                .multi_line(true)
                .crlf(true)
                .build()
                .ok()
        } else {
            None
        };
        Ok(Self {
            kind: PatternKind::Regex {
                line,
                chunk,
                uses_line_anchors,
                case_insensitive,
            },
        })
    }

    fn is_match_line(&self, line: &str) -> bool {
        match &self.kind {
            PatternKind::Literal(needle) => line.contains(needle),
            PatternKind::AsciiCaseInsensitiveLiteral { regex } => regex.is_match(line),
            PatternKind::Regex { line: regex, .. } => regex.is_match(line),
        }
    }

    fn requires_ascii_chunks(&self) -> bool {
        matches!(self.kind, PatternKind::AsciiCaseInsensitiveLiteral { .. })
    }

    fn needs_turkish_i_fallback(&self) -> bool {
        matches!(
            self.kind,
            PatternKind::Regex {
                case_insensitive: true,
                ..
            }
        )
    }
}

/// Per-file bounds and display metadata for scanning with a [`CompiledPattern`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanOptions {
    /// Display path used in emitted records.
    pub display_path: String,
    /// Number of lines retained before and after a match.
    pub context_lines: usize,
    /// Number of matches that may still be retained across the whole search.
    pub remaining_matches: usize,
    /// Lines already retained for earlier files.
    pub prior_lines: usize,
    /// UTF-8 bytes already retained for earlier files, including their separators.
    pub prior_bytes: usize,
    /// Whether a `--` context-group separator precedes this file's first record.
    pub prefix_separator: bool,
    /// Maximum retained lines across the whole search.
    pub max_output_lines: usize,
    /// Maximum retained UTF-8 bytes across the whole search.
    pub max_output_bytes: usize,
    /// Maximum Unicode scalar values accepted in one source line.
    pub max_line_chars: usize,
    /// Unicode scalar values of a line shown in a record before it is clipped.
    pub max_display_chars: usize,
}

impl ScanOptions {
    fn validate(&self) -> Result<(), ScanError> {
        if self.max_line_chars == 0 {
            return Err(ScanError::InvalidConfig(
                "max_line_chars must be greater than zero".to_owned(),
            ));
        }
        if self.max_display_chars == 0 {
            return Err(ScanError::InvalidConfig(
                "max_display_chars must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Configuration for scanning one file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanConfig {
    /// Case-sensitive literal to find. Must not be empty.
    pub pattern: String,
    /// Display path used in emitted records.
    pub display_path: String,
    /// Number of lines retained before and after a match.
    pub context_lines: usize,
    /// Number of matches that may still be retained across the whole search.
    pub remaining_matches: usize,
    /// Lines already retained for earlier files.
    pub prior_lines: usize,
    /// UTF-8 bytes already retained for earlier files, including their separators.
    pub prior_bytes: usize,
    /// Whether a `--` context-group separator precedes this file's first record.
    pub prefix_separator: bool,
    /// Maximum retained lines across the whole search.
    pub max_output_lines: usize,
    /// Maximum retained UTF-8 bytes across the whole search.
    pub max_output_bytes: usize,
    /// Maximum Unicode scalar values accepted in one source line.
    pub max_line_chars: usize,
    /// Unicode scalar values of a line shown in a record before it is clipped.
    pub max_display_chars: usize,
}

impl ScanConfig {
    fn to_options(&self) -> ScanOptions {
        ScanOptions {
            display_path: self.display_path.clone(),
            context_lines: self.context_lines,
            remaining_matches: self.remaining_matches,
            prior_lines: self.prior_lines,
            prior_bytes: self.prior_bytes,
            prefix_separator: self.prefix_separator,
            max_output_lines: self.max_output_lines,
            max_output_bytes: self.max_output_bytes,
            max_line_chars: self.max_line_chars,
            max_display_chars: self.max_display_chars,
        }
    }
}

/// Terminal status of a scan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanStatus {
    /// Scanning completed or stopped at an output or match bound.
    Complete,
    /// The file contained NUL or invalid UTF-8; all results were discarded.
    Binary,
    /// Cancellation was requested; the results hold the records found before it.
    Cancelled,
    /// A line exceeded `max_line_chars`; all results were discarded.
    LineTooLong,
    /// The file requires Python-side matching (for example, non-ASCII text under
    /// case-insensitive literal search); all results were discarded.
    Fallback,
}

impl ScanStatus {
    /// Stable lowercase value used by language bindings.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Binary => "binary",
            Self::Cancelled => "cancelled",
            Self::LineTooLong => "line_too_long",
            Self::Fallback => "fallback",
        }
    }
}

/// Bounded records produced while scanning one file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanResult {
    /// Formatted match and context records, excluding a leading `--` separator.
    pub lines: Vec<String>,
    /// UTF-8 bytes contributed by `lines`, including line joiners but excluding `\n--`.
    pub byte_count: usize,
    /// Retained matching records.
    pub match_count: usize,
    /// Whether one additional match was observed after the match budget was spent.
    pub had_extra_match: bool,
    /// Whether a line or byte bound was reached.
    pub exhausted: bool,
    /// Terminal scan status.
    pub status: ScanStatus,
}

impl ScanResult {
    fn discarded(status: ScanStatus) -> Self {
        Self {
            lines: Vec::new(),
            byte_count: 0,
            match_count: 0,
            had_extra_match: false,
            exhausted: false,
            status,
        }
    }
}

/// Failure to configure, open, or read a native scan.
#[derive(Debug)]
pub enum ScanError {
    /// The caller supplied an invalid scan configuration.
    InvalidConfig(String),
    /// Opening or reading the duplicated descriptor failed.
    Io(io::Error),
    /// A source line exceeded the configured character limit. Used while scanning;
    /// `scan_literal` reports it as [`ScanStatus::LineTooLong`].
    LineTooLong { max_chars: usize },
    /// Descriptor duplication is not implemented on this target.
    UnsupportedTarget,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(message) => formatter.write_str(message),
            Self::Io(error) => write!(formatter, "native grep I/O error: {error}"),
            Self::LineTooLong { max_chars } => {
                write!(
                    formatter,
                    "grep encountered a line longer than {max_chars} characters"
                )
            }
            Self::UnsupportedTarget => formatter
                .write_str("native descriptor scanning is supported only on Linux and macOS"),
        }
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ScanError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Duplicates an already authorized descriptor and scans its current file.
///
/// The filesystem pathname originally used to authorize and open the file is never reopened.
pub fn scan_literal_fd(
    descriptor: i64,
    config: &ScanConfig,
    cancellation: &AtomicBool,
) -> Result<ScanResult, ScanError> {
    let pattern = CompiledPattern::compile(&config.pattern, true, false)?;
    let options = config.to_options();
    scan_pattern_fd(descriptor, &pattern, &options, cancellation)
}

/// Duplicates an already authorized descriptor and scans it with a [`CompiledPattern`].
///
/// The filesystem pathname originally used to authorize and open the file is never reopened.
pub fn scan_pattern_fd(
    descriptor: i64,
    pattern: &CompiledPattern,
    options: &ScanOptions,
    cancellation: &AtomicBool,
) -> Result<ScanResult, ScanError> {
    let mut file = open_descriptor(descriptor)?;
    scan_pattern(&mut file, pattern, options, cancellation)
}

/// Scans valid UTF-8 from `reader` for a bounded, case-sensitive literal.
///
/// A file with a line longer than `max_line_chars` is discarded like a binary one,
/// so a directory search can skip it and keep its other results.
pub fn scan_literal(
    reader: &mut impl Read,
    config: &ScanConfig,
    cancellation: &AtomicBool,
) -> Result<ScanResult, ScanError> {
    let pattern = CompiledPattern::compile(&config.pattern, true, false)?;
    let options = config.to_options();
    scan_pattern(reader, &pattern, &options, cancellation)
}

/// Scans valid UTF-8 from `reader` with a precompiled literal or regex pattern.
///
/// A file with a line longer than `max_line_chars` is discarded like a binary one,
/// so a directory search can skip it and keep its other results.
pub fn scan_pattern(
    reader: &mut impl Read,
    pattern: &CompiledPattern,
    options: &ScanOptions,
    cancellation: &AtomicBool,
) -> Result<ScanResult, ScanError> {
    match scan_pattern_lines(reader, pattern, options, cancellation) {
        Err(ScanError::LineTooLong { .. }) => Ok(ScanResult::discarded(ScanStatus::LineTooLong)),
        outcome => outcome,
    }
}

fn scan_pattern_lines(
    reader: &mut impl Read,
    pattern: &CompiledPattern,
    options: &ScanOptions,
    cancellation: &AtomicBool,
) -> Result<ScanResult, ScanError> {
    options.validate()?;
    let mut scanner = Scanner::new(pattern, options, cancellation);
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    let mut pending_utf8 = Vec::with_capacity(4);

    loop {
        if scanner.cancelled() {
            return Ok(scanner.finish());
        }
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if buffer[..read].contains(&0) {
            return Ok(ScanResult::discarded(ScanStatus::Binary));
        }

        if pending_utf8.is_empty() {
            match process_utf8_chunk(&buffer[..read], &mut scanner)? {
                ChunkOutcome::Continue => {}
                ChunkOutcome::Incomplete(suffix) => pending_utf8.extend_from_slice(suffix),
                ChunkOutcome::Binary => {
                    return Ok(ScanResult::discarded(ScanStatus::Binary));
                }
                ChunkOutcome::Fallback => {
                    return Ok(ScanResult::discarded(ScanStatus::Fallback));
                }
                ChunkOutcome::Stopped => return Ok(scanner.finish()),
            }
        } else {
            pending_utf8.extend_from_slice(&buffer[..read]);
            let combined = std::mem::take(&mut pending_utf8);
            match process_utf8_chunk(&combined, &mut scanner)? {
                ChunkOutcome::Continue => {}
                ChunkOutcome::Incomplete(suffix) => pending_utf8.extend_from_slice(suffix),
                ChunkOutcome::Binary => {
                    return Ok(ScanResult::discarded(ScanStatus::Binary));
                }
                ChunkOutcome::Fallback => {
                    return Ok(ScanResult::discarded(ScanStatus::Fallback));
                }
                ChunkOutcome::Stopped => return Ok(scanner.finish()),
            }
        }
    }

    if !pending_utf8.is_empty() {
        return Ok(ScanResult::discarded(ScanStatus::Binary));
    }
    if scanner.cancelled() {
        return Ok(scanner.finish());
    }
    scanner.end_of_file()?;
    Ok(scanner.finish())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_descriptor(descriptor: i64) -> Result<File, ScanError> {
    if descriptor < 0 {
        return Err(ScanError::InvalidConfig(
            "file descriptor must be non-negative".to_owned(),
        ));
    }
    #[cfg(target_os = "linux")]
    let path = format!("/proc/self/fd/{descriptor}");
    #[cfg(target_os = "macos")]
    let path = format!("/dev/fd/{descriptor}");
    Ok(File::open(path)?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_descriptor(_descriptor: i64) -> Result<File, ScanError> {
    Err(ScanError::UnsupportedTarget)
}

enum ChunkOutcome<'a> {
    Continue,
    Incomplete(&'a [u8]),
    Binary,
    Fallback,
    Stopped,
}

fn process_utf8_chunk<'a>(
    bytes: &'a [u8],
    scanner: &mut Scanner<'_>,
) -> Result<ChunkOutcome<'a>, ScanError> {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            if scanner.pattern.requires_ascii_chunks() && !text.is_ascii() {
                return Ok(ChunkOutcome::Fallback);
            }
            if scanner.pattern.needs_turkish_i_fallback()
                && !text.is_ascii()
                && text.contains(['\u{0130}', '\u{0131}'])
            {
                return Ok(ChunkOutcome::Fallback);
            }
            if scanner.push_text(text)? {
                Ok(ChunkOutcome::Stopped)
            } else {
                Ok(ChunkOutcome::Continue)
            }
        }
        Err(error) => {
            if error.error_len().is_some() {
                return Ok(ChunkOutcome::Binary);
            }
            let valid = &bytes[..error.valid_up_to()];
            // SAFETY is unnecessary: `valid_up_to` identifies a valid UTF-8 prefix.
            let valid = std::str::from_utf8(valid).map_err(|_| {
                ScanError::InvalidConfig("UTF-8 validator returned an invalid prefix".to_owned())
            })?;
            if scanner.pattern.requires_ascii_chunks() {
                // An incomplete UTF-8 sequence at the chunk tail is always non-ASCII.
                return Ok(ChunkOutcome::Fallback);
            }
            if scanner.pattern.needs_turkish_i_fallback()
                && !valid.is_ascii()
                && valid.contains(['\u{0130}', '\u{0131}'])
            {
                return Ok(ChunkOutcome::Fallback);
            }
            if scanner.push_text(valid)? {
                return Ok(ChunkOutcome::Stopped);
            }
            Ok(ChunkOutcome::Incomplete(&bytes[error.valid_up_to()..]))
        }
    }
}

struct Scanner<'a> {
    pattern: &'a CompiledPattern,
    options: &'a ScanOptions,
    cancellation: &'a AtomicBool,
    output: BoundedOutput,
    preceding: VecDeque<(usize, String)>,
    current_line: String,
    current_line_chars: usize,
    pending_carriage_return: bool,
    line_number: usize,
    group_end: usize,
    last_emitted_line: usize,
    match_count: usize,
    had_extra_match: bool,
}

impl<'a> Scanner<'a> {
    fn new(
        pattern: &'a CompiledPattern,
        options: &'a ScanOptions,
        cancellation: &'a AtomicBool,
    ) -> Self {
        Self {
            pattern,
            options,
            cancellation,
            output: BoundedOutput::new(options),
            preceding: VecDeque::new(),
            current_line: String::new(),
            current_line_chars: 0,
            pending_carriage_return: false,
            line_number: 0,
            group_end: 0,
            last_emitted_line: 0,
            match_count: 0,
            had_extra_match: false,
        }
    }

    fn cancelled(&self) -> bool {
        self.cancellation.load(Ordering::Relaxed)
    }

    /// Scans one validated chunk, returning true once scanning can stop.
    ///
    /// A line ending in `\r` at the end of the chunk is not emitted until the next chunk
    /// shows whether `\n` follows, so the next chunk's binary check still runs first.
    fn push_text(&mut self, text: &str) -> Result<bool, ScanError> {
        if self.cancelled() {
            return Ok(true);
        }
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            return Ok(false);
        }
        let mut start = 0;
        if self.pending_carriage_return {
            self.pending_carriage_return = false;
            if self.emit_current_line()? {
                return Ok(true);
            }
            if bytes[0] == b'\n' {
                start = 1;
            }
        }
        let mut chunk_cursor = ChunkMatchCursor::new(self.pattern, text, start);
        while let Some((end, width)) = next_line_boundary(bytes, start) {
            let segment = &text[start..end];
            self.check_line_length(segment)?;
            if bytes[end] == b'\r' && end + 1 == bytes.len() {
                self.current_line.push_str(segment);
                self.current_line_chars = self
                    .current_line_chars
                    .saturating_add(segment.chars().count());
                self.pending_carriage_return = true;
                return Ok(false);
            }
            let stop = if self.current_line.is_empty() {
                let is_match = chunk_cursor.matches_line(self.pattern, text, start, end);
                self.emit_line(segment, is_match)
            } else {
                self.current_line.push_str(segment);
                self.emit_current_line()
            }?;
            if stop {
                return Ok(true);
            }
            start = end + width;
            if width == 1 && bytes[end] == b'\r' && bytes[start] == b'\n' {
                start += 1;
            }
        }
        let rest = &text[start..];
        self.check_line_length(rest)?;
        self.current_line.push_str(rest);
        self.current_line_chars = self.current_line_chars.saturating_add(rest.chars().count());
        Ok(false)
    }

    /// Fails when `segment` would take the current line past the character limit.
    fn check_line_length(&self, segment: &str) -> Result<(), ScanError> {
        let max_chars = self.options.max_line_chars;
        // A line has at most as many characters as bytes, so count only long ones.
        if self.current_line.len().saturating_add(segment.len()) > max_chars
            && self
                .current_line_chars
                .saturating_add(segment.chars().count())
                > max_chars
        {
            return Err(ScanError::LineTooLong { max_chars });
        }
        Ok(())
    }

    fn end_of_file(&mut self) -> Result<(), ScanError> {
        if self.pending_carriage_return || !self.current_line.is_empty() {
            self.emit_current_line()?;
            self.pending_carriage_return = false;
        }
        Ok(())
    }

    fn emit_current_line(&mut self) -> Result<bool, ScanError> {
        let line = std::mem::take(&mut self.current_line);
        self.current_line_chars = 0;
        let is_match = self.pattern.is_match_line(&line);
        self.emit_line(&line, is_match)
    }

    /// Returns true once scanning can stop without looking at more input.
    fn emit_line(&mut self, line: &str, is_match: bool) -> Result<bool, ScanError> {
        if self.cancelled() {
            return Ok(true);
        }
        self.line_number = self.line_number.saturating_add(1);

        if is_match {
            if self.match_count >= self.options.remaining_matches {
                self.had_extra_match = true;
            } else {
                self.match_count += 1;
                if self.line_number > self.group_end {
                    for (number, text) in &self.preceding {
                        if *number > self.last_emitted_line {
                            self.output
                                .append(format_record(self.options, *number, text, false), false);
                            self.last_emitted_line = *number;
                            if self.output.exhausted {
                                break;
                            }
                        }
                    }
                }
                self.output.append(
                    format_record(self.options, self.line_number, line, true),
                    true,
                );
                self.last_emitted_line = self.line_number;
                self.group_end = self
                    .group_end
                    .max(self.line_number.saturating_add(self.options.context_lines));
            }
        } else if self.line_number <= self.group_end {
            self.output.append(
                format_record(self.options, self.line_number, line, false),
                false,
            );
            self.last_emitted_line = self.line_number;
        }

        if self.options.context_lines > 0 {
            if self.preceding.len() == self.options.context_lines {
                self.preceding.pop_front();
            }
            self.preceding
                .push_back((self.line_number, line.to_owned()));
        }
        Ok(self.output.exhausted || self.had_extra_match || self.cancelled())
    }

    fn finish(self) -> ScanResult {
        // A search stopped at its deadline reports what it found so far.
        let status = if self.cancelled() {
            ScanStatus::Cancelled
        } else {
            ScanStatus::Complete
        };
        ScanResult {
            lines: self.output.lines,
            byte_count: self.output.byte_count,
            match_count: self.match_count,
            had_extra_match: self.had_extra_match,
            exhausted: self.output.exhausted,
            status,
        }
    }
}

enum ChunkMatchCursor {
    /// Next literal hit byte offset at or after the current line start.
    Literal(Option<usize>),
    /// Next `(start, end)` match span for an ASCII case-insensitive literal.
    AsciiLiteral(Option<(usize, usize)>),
    /// Next candidate match start byte offset from the multiline chunk prefilter.
    RegexPrefilter(Option<usize>),
    /// Check each line directly with `CompiledPattern::is_match_line`.
    PerLine,
}

impl ChunkMatchCursor {
    fn new(pattern: &CompiledPattern, text: &str, start: usize) -> Self {
        match &pattern.kind {
            PatternKind::Literal(needle) => Self::Literal(find_from(text, needle, start)),
            PatternKind::AsciiCaseInsensitiveLiteral { regex } => {
                Self::AsciiLiteral(regex.find_at(text, start).map(|m| (m.start(), m.end())))
            }
            PatternKind::Regex {
                chunk: Some(chunk_re),
                uses_line_anchors,
                ..
            } if !uses_line_anchors || has_only_lf_or_crlf(&text.as_bytes()[start..]) => {
                Self::RegexPrefilter(chunk_re.find_at(text, start).map(|m| m.start()))
            }
            PatternKind::Regex { .. } => Self::PerLine,
        }
    }

    fn matches_line(
        &mut self,
        pattern: &CompiledPattern,
        text: &str,
        start: usize,
        end: usize,
    ) -> bool {
        match (self, &pattern.kind) {
            (Self::Literal(next_hit), PatternKind::Literal(needle)) => {
                if next_hit.is_some_and(|hit| hit < start) {
                    *next_hit = find_from(text, needle, start);
                }
                next_hit.is_some_and(|hit| hit + needle.len() <= end)
            }
            (Self::AsciiLiteral(next_hit), PatternKind::AsciiCaseInsensitiveLiteral { regex }) => {
                if next_hit.is_some_and(|(hit_start, _)| hit_start < start) {
                    *next_hit = regex.find_at(text, start).map(|m| (m.start(), m.end()));
                }
                next_hit.is_some_and(|(_, hit_end)| hit_end <= end)
            }
            (
                Self::RegexPrefilter(next_hit),
                PatternKind::Regex {
                    line,
                    chunk: Some(chunk_re),
                    ..
                },
            ) => {
                if next_hit.is_some_and(|hit_start| hit_start < start) {
                    *next_hit = chunk_re.find_at(text, start).map(|m| m.start());
                }
                if next_hit.is_none_or(|hit_start| hit_start > end) {
                    return false;
                }
                line.is_match(&text[start..end])
            }
            _ => pattern.is_match_line(&text[start..end]),
        }
    }
}

/// Analyzes whether a pattern can safely use a `multi_line + crlf` chunk prefilter,
/// whether it contains unescaped `^`/`$` line anchors, and whether it enables inline `(?i)`.
///
/// String-wide anchors (`\A`, `\z`) and inline flag clears (`(?-m)`, `(?-R)`) depend on
/// the exact single-line string boundary rather than `\n`/`\r\n`, so those patterns are
/// matched line by line instead.
fn analyze_pattern(pattern: &str) -> (bool, bool, bool) {
    let bytes = pattern.as_bytes();
    let mut index = 0;
    let mut in_class = false;
    let mut prefilter_safe = true;
    let mut uses_line_anchors = false;
    let mut has_inline_i = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            if !in_class && matches!(bytes.get(index + 1), Some(b'A' | b'z')) {
                prefilter_safe = false;
                uses_line_anchors = true;
            }
            index += 2;
            continue;
        }
        if !in_class && byte == b'[' {
            in_class = true;
            index += 1;
            if bytes.get(index) == Some(&b'^') {
                index += 1;
            }
            if bytes.get(index) == Some(&b']') {
                index += 1;
            }
            continue;
        }
        if in_class && byte == b']' {
            in_class = false;
            index += 1;
            continue;
        }
        if !in_class && matches!(byte, b'^' | b'$') {
            uses_line_anchors = true;
        }
        if !in_class && byte == b'(' && bytes.get(index + 1) == Some(&b'?') {
            // Check inline flag directives `(?flags)` or `(?flags:...)`.
            let mut cursor = index + 2;
            let mut negated = false;
            while let Some(&flag) = bytes.get(cursor) {
                match flag {
                    b'-' => negated = true,
                    b'i' if !negated => has_inline_i = true,
                    b'm' | b'R' if negated => {
                        prefilter_safe = false;
                        uses_line_anchors = true;
                    }
                    b'x' => {
                        prefilter_safe = false;
                        uses_line_anchors = true;
                    }
                    b'i' | b'm' | b's' | b'u' | b'U' | b'R' => {}
                    b':' | b')' => break,
                    _ => break,
                }
                cursor += 1;
            }
        }
        index += 1;
    }
    (prefilter_safe, uses_line_anchors, has_inline_i)
}

/// Returns whether every line boundary in `bytes` is `\n` or `\r\n` (no lone `\r` or
/// non-ASCII/vertical line separators).
fn has_only_lf_or_crlf(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if LINE_BOUNDARY_BYTES[usize::from(byte)] && byte != b'\n' {
            match byte {
                b'\r' => {
                    if bytes.get(index + 1) != Some(&b'\n') {
                        return false;
                    }
                    index += 2;
                    continue;
                }
                0x85 => {
                    if index > 0 && bytes[index - 1] == 0xc2 {
                        return false;
                    }
                }
                0xa8 | 0xa9 => {
                    if index > 1 && bytes[index - 2..index] == [0xe2, 0x80] {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        index += 1;
    }
    true
}

fn find_from(text: &str, pattern: &str, start: usize) -> Option<usize> {
    text[start..].find(pattern).map(|offset| start + offset)
}

/// Bytes that end a line on their own or as the last byte of U+0085, U+2028 or U+2029.
const LINE_BOUNDARY_BYTES: [bool; 256] = {
    let mut table = [false; 256];
    let mut index = 0;
    let boundaries = [b'\n', b'\r', 0x0b, 0x0c, 0x1c, 0x1d, 0x1e, 0x85, 0xa8, 0xa9];
    while index < boundaries.len() {
        table[boundaries[index] as usize] = true;
        index += 1;
    }
    table
};

/// Finds the next `str::splitlines` boundary at or after `start` in valid UTF-8.
///
/// Returns the boundary's byte offset and width. `\r\n` is reported as `\r`; the
/// caller decides whether `\n` follows.
fn next_line_boundary(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut from = start;
    while let Some(offset) = bytes[from..]
        .iter()
        .position(|&byte| LINE_BOUNDARY_BYTES[usize::from(byte)])
    {
        let at = from + offset;
        match bytes[at] {
            // Continuation bytes: a boundary only as the end of C2 85 or E2 80 A8/A9.
            // Earlier bytes of the same character are always at or after `start`.
            0x85 if at > start && bytes[at - 1] == 0xc2 => return Some((at - 1, 2)),
            0xa8 | 0xa9 if at > start + 1 && bytes[at - 2..at] == [0xe2, 0x80] => {
                return Some((at - 2, 3));
            }
            0x85 | 0xa8 | 0xa9 => from = at + 1,
            _ => return Some((at, 1)),
        }
    }
    None
}

struct BoundedOutput {
    prior_lines: usize,
    prior_bytes: usize,
    prefix_separator: bool,
    max_lines: usize,
    max_bytes: usize,
    lines: Vec<String>,
    byte_count: usize,
    exhausted: bool,
}

impl BoundedOutput {
    fn new(options: &ScanOptions) -> Self {
        Self {
            prior_lines: options.prior_lines,
            prior_bytes: options.prior_bytes,
            prefix_separator: options.prefix_separator,
            max_lines: options.max_output_lines,
            max_bytes: options.max_output_bytes,
            lines: Vec::new(),
            byte_count: 0,
            exhausted: false,
        }
    }

    fn append(&mut self, record: String, preserve_match: bool) {
        let separator_lines = usize::from(self.prefix_separator && self.lines.is_empty());
        let separator_bytes = if separator_lines == 1 { 3 } else { 0 };
        let newline_bytes =
            usize::from(self.prior_lines > 0 || !self.lines.is_empty() || separator_lines > 0);
        let total_lines = self
            .prior_lines
            .saturating_add(separator_lines)
            .saturating_add(self.lines.len())
            .saturating_add(1);
        let total_bytes = self
            .prior_bytes
            .saturating_add(separator_bytes)
            .saturating_add(self.byte_count)
            .saturating_add(record.len())
            .saturating_add(newline_bytes);
        let would_exceed = total_lines > self.max_lines || total_bytes > self.max_bytes;
        if would_exceed && !preserve_match {
            self.exhausted = true;
            return;
        }
        self.byte_count = self
            .byte_count
            .saturating_add(record.len())
            .saturating_add(newline_bytes);
        self.lines.push(record);
        self.exhausted = would_exceed;
    }
}

fn format_record(options: &ScanOptions, line_number: usize, line: &str, is_match: bool) -> String {
    let display_path = &options.display_path;
    let separator = if is_match { ':' } else { '-' };
    match line.char_indices().nth(options.max_display_chars) {
        None => format!("{display_path}{separator}{line_number}{separator}{line}"),
        Some((cut, _)) => {
            let omitted = line[cut..].chars().count();
            let shown = &line[..cut];
            format!(
                "{display_path}{separator}{line_number}{separator}{shown}... [{omitted} more characters]"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};

    fn config(pattern: &str) -> ScanConfig {
        ScanConfig {
            pattern: pattern.to_owned(),
            display_path: "src/data.txt".to_owned(),
            context_lines: 0,
            remaining_matches: 100,
            prior_lines: 0,
            prior_bytes: 0,
            prefix_separator: false,
            max_output_lines: 2_000,
            max_output_bytes: 50_000,
            max_line_chars: 1_000_000,
            max_display_chars: 500,
        }
    }

    fn scan(bytes: &[u8], config: &ScanConfig) -> Result<ScanResult, ScanError> {
        scan_literal(&mut Cursor::new(bytes), config, &AtomicBool::new(false))
    }

    #[test]
    fn scans_literal_unicode_and_all_splitlines_boundaries() {
        let text = "β needle\nβ needle\rβ needle\r\nβ needle\u{000b}β needle\u{000c}β needle\u{001c}β needle\u{001d}β needle\u{001e}β needle\u{0085}β needle\u{2028}β needle\u{2029}β needle";
        let result = scan(text.as_bytes(), &config("β needle")).unwrap();

        assert_eq!(result.lines.len(), 12);
        assert_eq!(result.lines[0], "src/data.txt:1:β needle");
        assert_eq!(result.lines[11], "src/data.txt:12:β needle");
        assert_eq!(result.match_count, 12);
        assert_eq!(result.status, ScanStatus::Complete);
    }

    #[test]
    fn preserves_context_groups_and_record_separators() {
        let mut config = config("hit");
        config.context_lines = 1;
        let result = scan(b"before\nhit\nafter\ngap\nhit again\ntail\n", &config).unwrap();

        assert_eq!(
            result.lines,
            [
                "src/data.txt-1-before",
                "src/data.txt:2:hit",
                "src/data.txt-3-after",
                "src/data.txt-4-gap",
                "src/data.txt:5:hit again",
                "src/data.txt-6-tail",
            ]
        );
        assert_eq!(result.match_count, 2);
    }

    #[test]
    fn match_budget_uses_one_match_lookahead() {
        let mut config = config("hit");
        config.remaining_matches = 1;
        let result = scan(b"hit one\nnope\nhit two\nnever read", &config).unwrap();

        assert_eq!(result.lines, ["src/data.txt:1:hit one"]);
        assert_eq!(result.match_count, 1);
        assert!(result.had_extra_match);
    }

    #[test]
    fn bounds_include_prefix_separator_and_preserve_oversized_match() {
        let mut config = config("hit");
        config.prior_lines = 1;
        config.prior_bytes = 8;
        config.prefix_separator = true;
        config.max_output_lines = 2;
        config.max_output_bytes = 10;
        let result = scan(b"hit with a long record\n", &config).unwrap();

        assert_eq!(result.lines, ["src/data.txt:1:hit with a long record"]);
        assert_eq!(result.byte_count, result.lines[0].len() + 1);
        assert_eq!(result.match_count, 1);
        assert!(result.exhausted);
    }

    #[test]
    fn context_over_byte_bound_is_omitted_before_preserved_match() {
        let mut config = config("hit");
        config.context_lines = 1;
        config.max_output_bytes = 0;
        let result = scan(b"before\nhit\n", &config).unwrap();

        assert_eq!(result.lines, ["src/data.txt:2:hit"]);
        assert_eq!(result.byte_count, result.lines[0].len());
        assert_eq!(result.match_count, 1);
        assert!(result.exhausted);
    }

    #[test]
    fn exact_output_byte_bound_is_not_exhausted() {
        let expected = "src/data.txt:1:hit";
        let mut config = config("hit");
        config.max_output_bytes = expected.len();
        let result = scan(b"hit\n", &config).unwrap();

        assert_eq!(result.lines, [expected]);
        assert_eq!(result.byte_count, expected.len());
        assert!(!result.exhausted);
    }

    #[test]
    fn context_record_exhaustion_stops_before_unneeded_input() {
        let mut config = config("hit");
        config.context_lines = 1;
        config.max_output_lines = 1;
        let result = scan(b"hit\nafter\nhit again\n", &config).unwrap();

        assert_eq!(result.lines, ["src/data.txt:1:hit"]);
        assert_eq!(result.match_count, 1);
        assert!(result.exhausted);
        assert!(!result.had_extra_match);
    }

    #[test]
    fn binary_and_invalid_utf8_discard_pending_results() {
        for bytes in [
            b"hit\nthen\0binary".as_slice(),
            b"hit\nthen\xffinvalid".as_slice(),
        ] {
            let result = scan(bytes, &config("hit")).unwrap();
            assert_eq!(result, ScanResult::discarded(ScanStatus::Binary));
        }
    }

    #[test]
    fn discards_lines_over_character_limit() {
        let mut config = config("x");
        config.max_line_chars = 3;
        let result = scan("x\néééé\n".as_bytes(), &config).unwrap();
        assert_eq!(result, ScanResult::discarded(ScanStatus::LineTooLong));
    }

    #[test]
    fn rejects_invalid_configuration() {
        let mut empty_pattern = config("");
        assert!(matches!(
            scan(b"text", &empty_pattern).unwrap_err(),
            ScanError::InvalidConfig(_)
        ));

        empty_pattern.pattern = "text".to_owned();
        empty_pattern.max_line_chars = 0;
        assert!(matches!(
            scan(b"text", &empty_pattern).unwrap_err(),
            ScanError::InvalidConfig(_)
        ));

        empty_pattern.max_line_chars = 1_000_000;
        empty_pattern.max_display_chars = 0;
        assert!(matches!(
            scan(b"text", &empty_pattern).unwrap_err(),
            ScanError::InvalidConfig(_)
        ));
    }

    #[test]
    fn clips_long_lines_by_character() {
        let mut config = config("needle");
        config.max_display_chars = 8;
        let result = scan("ββ needle ββββ\nshort needle\n".as_bytes(), &config).unwrap();

        assert_eq!(
            result.lines,
            [
                "src/data.txt:1:ββ needl... [6 more characters]",
                "src/data.txt:2:short ne... [4 more characters]",
            ]
        );
    }

    struct ChunkedReader {
        bytes: Cursor<Vec<u8>>,
        chunk_size: usize,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let limit = buffer.len().min(self.chunk_size);
            self.bytes.read(&mut buffer[..limit])
        }
    }

    #[test]
    fn preserves_crlf_and_utf8_across_read_chunks() {
        let mut reader = ChunkedReader {
            bytes: Cursor::new("one\r\nβ needle\rthree".as_bytes().to_vec()),
            chunk_size: 1,
        };
        let result =
            scan_literal(&mut reader, &config("β needle"), &AtomicBool::new(false)).unwrap();

        assert_eq!(result.lines, ["src/data.txt:2:β needle"]);
    }

    fn scan_in_chunks(bytes: &[u8], config: &ScanConfig, chunk_size: usize) -> ScanResult {
        let mut reader = ChunkedReader {
            bytes: Cursor::new(bytes.to_vec()),
            chunk_size,
        };
        scan_literal(&mut reader, config, &AtomicBool::new(false)).unwrap()
    }

    /// Lines as Python's `str.splitlines` returns them, the Python backend's reference.
    fn splitlines(text: &str) -> Vec<&str> {
        let mut lines = Vec::new();
        let mut rest = text;
        while let Some(end) = rest.find([
            '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
            '\u{2029}',
        ]) {
            lines.push(&rest[..end]);
            let boundary = rest[end..]
                .chars()
                .next()
                .expect("find returned a character");
            rest = &rest[end + boundary.len_utf8()..];
            if boundary == '\r' {
                rest = rest.strip_prefix('\n').unwrap_or(rest);
            }
        }
        if !rest.is_empty() {
            lines.push(rest);
        }
        lines
    }

    #[test]
    fn matches_splitlines_at_any_chunking() {
        let pieces = [
            "hit", "h", "it", "é", "Å", "\u{2026}", "\u{a8}", "\n", "\r", "\r\n", "\u{b}", "\u{c}",
            "\u{1c}", "\u{1d}", "\u{1e}", "\u{85}", "\u{2028}", "\u{2029}",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..500 {
            let mut text = String::new();
            for _ in 0..30 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                text.push_str(pieces[(state % pieces.len() as u64) as usize]);
            }
            let expected: Vec<String> = splitlines(&text)
                .iter()
                .enumerate()
                .filter(|(_, line)| line.contains("hit"))
                .map(|(index, line)| format!("src/data.txt:{}:{line}", index + 1))
                .collect();
            for chunk_size in [1, 2, 3, 7, READ_BUFFER_BYTES] {
                let result = scan_in_chunks(text.as_bytes(), &config("hit"), chunk_size);
                assert_eq!(
                    result.lines, expected,
                    "{text:?} in {chunk_size}-byte chunks"
                );
            }
        }
    }

    #[test]
    fn pattern_across_boundary_never_matches() {
        let result = scan(b"hi\nt\nhi\r\nt\n", &config("hi\nt")).unwrap();

        assert!(result.lines.is_empty());
        assert_eq!(result.match_count, 0);
    }

    #[test]
    fn trailing_carriage_return_waits_for_next_chunk() {
        // The second line ends in `\r` at a chunk end, so it is not emitted (and cannot
        // stop the scan) before the next chunk's NUL marks the file binary.
        let mut config = config("hit");
        config.remaining_matches = 1;
        let result = scan_in_chunks(b"hit\nhit\r\0", &config, 8);

        assert_eq!(result, ScanResult::discarded(ScanStatus::Binary));
    }

    #[test]
    fn consecutive_and_trailing_boundaries_preserve_line_numbers() {
        let result = scan(b"\n\r\n\rhit\n", &config("hit")).unwrap();

        assert_eq!(result.lines, ["src/data.txt:4:hit"]);
    }

    #[test]
    fn incomplete_utf8_at_end_discards_pending_results() {
        let result = scan(b"hit\ntruncated \xe2\x82", &config("hit")).unwrap();

        assert_eq!(result, ScanResult::discarded(ScanStatus::Binary));
    }

    #[test]
    fn cancellation_keeps_records_found() {
        struct CancellingReader<'a> {
            inner: Cursor<&'a [u8]>,
            cancellation: &'a AtomicBool,
            reads: usize,
        }

        impl Read for CancellingReader<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.reads > 1 {
                    self.cancellation.store(true, Ordering::Relaxed);
                }
                let read_limit = buffer.len().min(4);
                self.inner.read(&mut buffer[..read_limit])
            }
        }

        let cancellation = AtomicBool::new(false);
        let mut reader = CancellingReader {
            inner: Cursor::new(b"hit\nmore\n".as_slice()),
            cancellation: &cancellation,
            reads: 0,
        };
        let result = scan_literal(&mut reader, &config("hit"), &cancellation).unwrap();

        assert_eq!(
            result,
            ScanResult {
                lines: vec!["src/data.txt:1:hit".to_owned()],
                byte_count: "src/data.txt:1:hit".len(),
                match_count: 1,
                had_extra_match: false,
                exhausted: false,
                status: ScanStatus::Cancelled,
            }
        );
    }

    #[test]
    fn output_byte_count_uses_utf8_bytes_and_existing_output_newline() {
        let mut config = config("é");
        config.prior_lines = 1;
        config.prior_bytes = 4;
        let result = scan("é\n".as_bytes(), &config).unwrap();

        assert_eq!(result.lines, ["src/data.txt:1:é"]);
        assert_eq!(result.byte_count, result.lines[0].len() + 1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn scans_through_live_descriptor_path() {
        use std::os::fd::AsRawFd;

        let path = std::env::temp_dir().join(format!(
            "wisp-search-descriptor-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, b"before\nhit\nafter\n").unwrap();
        let file = File::open(&path).unwrap();
        let result = scan_literal_fd(
            i64::from(file.as_raw_fd()),
            &config("hit"),
            &AtomicBool::new(false),
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();

        assert_eq!(result.lines, ["src/data.txt:2:hit"]);
    }

    fn options() -> ScanOptions {
        ScanOptions {
            display_path: "src/data.txt".to_owned(),
            context_lines: 0,
            remaining_matches: 100,
            prior_lines: 0,
            prior_bytes: 0,
            prefix_separator: false,
            max_output_lines: 2_000,
            max_output_bytes: 50_000,
            max_line_chars: 1_000_000,
            max_display_chars: 500,
        }
    }

    #[test]
    fn regex_matches_anchors_and_unusual_line_boundaries_at_any_chunking() {
        let text = "foo\rbar\r\nfoo\u{2028}bar\n\nfoo\n";
        for (pattern, ignore_case, expected_lines) in [
            (
                "^foo$",
                false,
                vec![
                    "src/data.txt:1:foo",
                    "src/data.txt:3:foo",
                    "src/data.txt:6:foo",
                ],
            ),
            ("^$", false, vec!["src/data.txt:5:"]),
            (
                "(?-m)^BAR$",
                true,
                vec!["src/data.txt:2:bar", "src/data.txt:4:bar"],
            ),
            (
                "(?-R)^foo$",
                false,
                vec![
                    "src/data.txt:1:foo",
                    "src/data.txt:3:foo",
                    "src/data.txt:6:foo",
                ],
            ),
            (
                r"\Afoo\z",
                false,
                vec![
                    "src/data.txt:1:foo",
                    "src/data.txt:3:foo",
                    "src/data.txt:6:foo",
                ],
            ),
            ("(?s)foo.*bar", false, vec![]),
        ] {
            let compiled = CompiledPattern::compile(pattern, false, ignore_case).unwrap();
            for chunk_size in [1, 2, 3, 7, READ_BUFFER_BYTES] {
                let mut reader = ChunkedReader {
                    bytes: Cursor::new(text.as_bytes().to_vec()),
                    chunk_size,
                };
                let result =
                    scan_pattern(&mut reader, &compiled, &options(), &AtomicBool::new(false))
                        .unwrap();
                assert_eq!(
                    result.lines, expected_lines,
                    "pattern={pattern:?}, chunk_size={chunk_size}"
                );
            }
        }
    }

    #[test]
    fn ascii_case_insensitive_literal_falls_back_on_non_ascii_chunks() {
        let compiled = CompiledPattern::compile("needle", true, true).unwrap();
        let ascii = scan_pattern(
            &mut Cursor::new(b"before\nNEEDLE\nafter\n"),
            &compiled,
            &options(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(ascii.status, ScanStatus::Complete);
        assert_eq!(ascii.lines, ["src/data.txt:2:NEEDLE"]);

        let non_ascii = scan_pattern(
            &mut Cursor::new("NEEDLE\nstraße\n".as_bytes()),
            &compiled,
            &options(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(non_ascii, ScanResult::discarded(ScanStatus::Fallback));

        assert!(matches!(
            CompiledPattern::compile("é", true, true).unwrap_err(),
            ScanError::InvalidConfig(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn batch_scan_tracks_separators_fallback_and_missing_files() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;

        let dir =
            std::env::temp_dir().join(format!("wisp-search-batch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "x\nNEEDLE\ny\n").unwrap();
        std::fs::write(dir.join("b.txt"), "straße\n").unwrap();
        std::fs::write(dir.join("c.txt"), "needle\n").unwrap();

        let dir_file = File::open(&dir).unwrap();
        let make_entry = |name: &str| {
            let meta = std::fs::symlink_metadata(dir.join(name)).unwrap();
            batch::BatchFile {
                leaf: name.as_bytes().to_vec(),
                display_path: name.to_owned(),
                device: meta.dev(),
                inode: meta.ino(),
            }
        };
        let mut files = vec![
            make_entry("a.txt"),
            batch::BatchFile {
                leaf: b"missing.txt".to_vec(),
                display_path: "missing.txt".to_owned(),
                device: 0,
                inode: 0,
            },
            make_entry("b.txt"),
            make_entry("c.txt"),
        ];
        // Tamper with nothing on a.txt; b.txt is non-ASCII and should trigger fallback_index=2.
        let pattern = CompiledPattern::compile("needle", true, true).unwrap();
        let batch_config = batch::BatchScanConfig {
            context_lines: 1,
            remaining_matches: 10,
            prior_lines: 0,
            prior_bytes: 0,
            max_output_lines: 100,
            max_output_bytes: 10_000,
            max_line_chars: 1_000_000,
            max_display_chars: 500,
        };
        let result = batch::scan_batch_at(
            dir_file.as_raw_fd(),
            &files,
            &pattern,
            &batch_config,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.lines, ["a.txt-1-x", "a.txt:2:NEEDLE", "a.txt-3-y"]);
        assert_eq!(result.match_count, 1);
        assert_eq!(result.fallback_index, Some(2));
        assert!(result.unreadable_files.is_empty());

        // Swapping identity skips the file silently.
        files[3].inode = files[3].inode.wrapping_add(1);
        let skipped = batch::scan_batch_at(
            dir_file.as_raw_fd(),
            &files[3..],
            &pattern,
            &batch_config,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(skipped.lines.is_empty());
        assert_eq!(skipped.fallback_index, None);

        // Negative directory descriptors (including AT_FDCWD) must be rejected.
        assert!(matches!(
            batch::scan_batch_at(-1, &[], &pattern, &batch_config, &AtomicBool::new(false))
                .unwrap_err(),
            ScanError::InvalidConfig(_)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
