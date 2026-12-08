//! Batch descriptor-relative scanning across pre-authorized files in one directory.
//!
//! Callers filter protected paths, ignore rules, and filename globs in Python, then
//! hand one directory's open descriptor and eligible entries here so each file is
//! opened once with `openat(O_NOFOLLOW)` and scanned without per-file Python bounces
//! or `/proc/self/fd` reopens.

use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::errno::Errno;
use nix::fcntl::openat;
use nix::sys::stat::{Mode, fstat};

use crate::walk::{Descriptor, file_flags, file_identity, is_regular};
use crate::{CompiledPattern, ScanError, ScanOptions, ScanStatus, scan_pattern};

/// One pre-authorized regular file inside the batch's open directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchFile {
    /// Raw single-component entry name relative to the directory descriptor.
    pub leaf: Vec<u8>,
    /// UTF-8 display path used in emitted match/context records and skip notices.
    pub display_path: String,
    /// `st_dev` observed during directory enumeration.
    pub device: u64,
    /// `st_ino` observed during directory enumeration.
    pub inode: u64,
}

/// Cross-file bounds carried into a directory batch scan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchScanConfig {
    /// Number of lines retained before and after a match.
    pub context_lines: usize,
    /// Remaining match budget across the whole grep call.
    pub remaining_matches: usize,
    /// Lines already retained by earlier files/batches.
    pub prior_lines: usize,
    /// UTF-8 bytes already retained by earlier files/batches.
    pub prior_bytes: usize,
    /// Maximum retained lines across the whole grep call.
    pub max_output_lines: usize,
    /// Maximum retained UTF-8 bytes across the whole grep call.
    pub max_output_bytes: usize,
    /// Maximum Unicode scalar values accepted in one source line.
    pub max_line_chars: usize,
    /// Unicode scalar values of a line shown in a record before clipping.
    pub max_display_chars: usize,
}

/// Aggregated result of scanning a directory batch in exact input order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchScanResult {
    /// Formatted records from this batch, including internal `--` separators between
    /// files when `context_lines > 0` and excluding any leading `--` before the batch.
    pub lines: Vec<String>,
    /// UTF-8 bytes contributed by `lines`, including joiners and internal `\n--`,
    /// excluding a leading `\n--` before the batch.
    pub byte_count: usize,
    /// Retained matching records across the scanned files.
    pub match_count: usize,
    /// Whether one additional match was observed after `remaining_matches` was spent.
    pub had_extra_match: bool,
    /// Whether a line or byte output bound was reached.
    pub exhausted: bool,
    /// Display paths skipped because a line exceeded `max_line_chars`.
    pub oversized_files: Vec<String>,
    /// `(display_path, raw_errno)` for files that failed to open or read.
    pub unreadable_files: Vec<(String, i32)>,
    /// Index in `files` of the first file that requires Python fallback (for example,
    /// non-ASCII content under case-insensitive literal search). Files before this
    /// index are already accounted for in this result; files from this index onward
    /// were not scanned.
    pub fallback_index: Option<usize>,
    /// Whether scanning stopped because cancellation was requested.
    pub cancelled: bool,
}

/// Opens and scans each pre-authorized file in `files` relative to `directory_fd`.
///
/// Each file is opened with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` and its
/// `fstat` `(st_dev, st_ino)` and regular-file mode are verified before reading.
///
/// # Errors
///
/// Returns [`ScanError::InvalidConfig`] if `config` has zero line or display limits.
pub fn scan_batch_at(
    directory_fd: RawFd,
    files: &[BatchFile],
    pattern: &CompiledPattern,
    config: &BatchScanConfig,
    cancellation: &AtomicBool,
) -> Result<BatchScanResult, ScanError> {
    if directory_fd < 0 {
        return Err(ScanError::InvalidConfig(
            "directory descriptor must be non-negative".to_owned(),
        ));
    }
    if config.max_line_chars == 0 {
        return Err(ScanError::InvalidConfig(
            "max_line_chars must be greater than zero".to_owned(),
        ));
    }
    if config.max_display_chars == 0 {
        return Err(ScanError::InvalidConfig(
            "max_display_chars must be greater than zero".to_owned(),
        ));
    }

    let mut result = BatchScanResult {
        lines: Vec::new(),
        byte_count: 0,
        match_count: 0,
        had_extra_match: false,
        exhausted: false,
        oversized_files: Vec::new(),
        unreadable_files: Vec::new(),
        fallback_index: None,
        cancelled: false,
    };

    for (index, file) in files.iter().enumerate() {
        if cancellation.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let mut descriptor = match open_verified_file(directory_fd, file) {
            OpenOutcome::Opened(descriptor) => descriptor,
            OpenOutcome::Changed => continue,
            OpenOutcome::Unreadable(code) => {
                result
                    .unreadable_files
                    .push((file.display_path.clone(), code));
                continue;
            }
        };

        // When earlier batches already produced output and context is enabled, Python
        // prepends one `--` separator line (`\n--`, 3 bytes) before this batch's first
        // record. Account for it when budgeting subsequent files in the same batch.
        let leading_sep_lines = usize::from(
            config.prior_lines > 0 && config.context_lines > 0 && !result.lines.is_empty(),
        );
        let leading_sep_bytes = leading_sep_lines * 3;
        let has_prior_output = config.prior_lines > 0 || !result.lines.is_empty();
        let options = ScanOptions {
            display_path: file.display_path.clone(),
            context_lines: config.context_lines,
            remaining_matches: config.remaining_matches.saturating_sub(result.match_count),
            prior_lines: config
                .prior_lines
                .saturating_add(leading_sep_lines)
                .saturating_add(result.lines.len()),
            prior_bytes: config
                .prior_bytes
                .saturating_add(leading_sep_bytes)
                .saturating_add(result.byte_count),
            prefix_separator: has_prior_output && config.context_lines > 0,
            max_output_lines: config.max_output_lines,
            max_output_bytes: config.max_output_bytes,
            max_line_chars: config.max_line_chars,
            max_display_chars: config.max_display_chars,
        };

        let scan = match scan_pattern(&mut descriptor, pattern, &options, cancellation) {
            Ok(scan) => scan,
            Err(ScanError::Io(io_error)) => {
                let code = io_error.raw_os_error().unwrap_or(Errno::EIO as i32);
                result
                    .unreadable_files
                    .push((file.display_path.clone(), code));
                continue;
            }
            Err(error) => return Err(error),
        };

        match scan.status {
            ScanStatus::Binary => continue,
            ScanStatus::LineTooLong => {
                result.oversized_files.push(file.display_path.clone());
                continue;
            }
            ScanStatus::Fallback => {
                result.fallback_index = Some(index);
                break;
            }
            ScanStatus::Complete | ScanStatus::Cancelled => {
                result.match_count = result.match_count.saturating_add(scan.match_count);
                if !scan.lines.is_empty() {
                    if config.context_lines > 0 && !result.lines.is_empty() {
                        result.lines.push("--".to_owned());
                        result.byte_count = result.byte_count.saturating_add(3);
                    }
                    result.lines.extend(scan.lines);
                    result.byte_count = result.byte_count.saturating_add(scan.byte_count);
                }
                if scan.status == ScanStatus::Cancelled {
                    result.cancelled = true;
                    break;
                }
                if scan.had_extra_match || scan.exhausted {
                    result.had_extra_match = scan.had_extra_match;
                    result.exhausted = scan.exhausted;
                    break;
                }
            }
        }
    }

    Ok(result)
}

enum OpenOutcome {
    Opened(Descriptor),
    Changed,
    Unreadable(i32),
}

fn open_verified_file(directory_fd: RawFd, file: &BatchFile) -> OpenOutcome {
    let descriptor = match openat(
        Some(directory_fd),
        file.leaf.as_slice(),
        file_flags(),
        Mode::empty(),
    ) {
        Ok(fd) => Descriptor(fd),
        Err(Errno::ENOENT | Errno::ELOOP | Errno::ENOTDIR) => return OpenOutcome::Changed,
        Err(error) => return OpenOutcome::Unreadable(error as i32),
    };
    let stat = match fstat(descriptor.0) {
        Ok(stat) => stat,
        Err(Errno::ENOENT | Errno::ELOOP | Errno::ENOTDIR) => return OpenOutcome::Changed,
        Err(error) => return OpenOutcome::Unreadable(error as i32),
    };
    if !is_regular(&stat) || file_identity(&stat) != (file.device, file.inode) {
        return OpenOutcome::Changed;
    }
    OpenOutcome::Opened(descriptor)
}
