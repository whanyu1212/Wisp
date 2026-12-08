//! Descriptor-relative directory stepper for `wisp.project_files`.
//!
//! Keeps open parent directory descriptors on an active DFS stack (`O_NOFOLLOW`),
//! counts every raw entry against the caller's global examination budget, filters
//! non-display-safe names and ASCII `IGNORED_DIRS`, and returns one directory at a
//! time so Python retains `ToolContext.protected_paths`, progress, timeout, and
//! cancellation policy.

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, RawFd};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, FcntlArg, fcntl};
use nix::sys::stat::{SFlag, fstat, fstatat};

use crate::walk::{file_identity, open_child_directory};

const MAX_PROJECT_PATH_CHARS: usize = 4_096;

/// One safe regular file or directory found in a project directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectDirEntry {
    /// Display-safe single-component UTF-8 entry name.
    pub name: String,
    /// True for a real directory (`S_IFDIR`), false for a regular file (`S_IFREG`).
    pub is_dir: bool,
    /// `st_dev` from the no-follow stat taken during enumeration.
    pub device: u64,
    /// `st_ino` from the same stat.
    pub inode: u64,
}

/// Outcome of advancing [`ProjectWalk`] by one directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectWalkStep {
    /// One complete directory's sorted entries (empty `relative` for the root).
    Directory {
        relative: String,
        depth: usize,
        examined: usize,
        entries: Vec<ProjectDirEntry>,
    },
    /// Enumerating the next directory reached the caller's remaining entry budget, so
    /// the entire directory was omitted to avoid filesystem-order-dependent prefixes.
    BudgetExhausted,
}

/// A descriptor-relative directory stepper driven by Python policy.
#[derive(Debug)]
pub struct ProjectWalk {
    root: Option<Dir>,
    ignored_dirs: HashSet<String>,
    frames: Vec<ProjectFrame>,
}

#[derive(Debug)]
struct ProjectFrame {
    directory: Dir,
    relative: String,
    depth: usize,
    pending_children: Vec<PendingChild>,
}

#[derive(Debug)]
struct PendingChild {
    name: String,
    device: u64,
    inode: u64,
}

impl ProjectWalk {
    /// Starts a walk at the already-authorized `root` directory descriptor.
    ///
    /// Duplicates `root` with `F_DUPFD_CLOEXEC`, so the caller still owns and closes
    /// `root`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if duplicating `root` or wrapping it as a `Dir` fails.
    pub fn new(root: RawFd, ignored_dirs: HashSet<String>) -> io::Result<Self> {
        let duplicate = fcntl(root, FcntlArg::F_DUPFD_CLOEXEC(0))?;
        let root = Dir::from_fd(duplicate)?;
        Ok(Self {
            root: Some(root),
            ignored_dirs,
            frames: Vec::new(),
        })
    }

    /// Scans the next directory on the active DFS stack, or returns `None` when done.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only when listing the root directory fails. Unreadable or
    /// replaced subdirectories are skipped silently.
    pub fn next_directory(&mut self, max_examined: usize) -> io::Result<Option<ProjectWalkStep>> {
        if let Some(mut root) = self.root.take() {
            return match scan_directory(&mut root, max_examined, &self.ignored_dirs) {
                ScanDirOutcome::Ok { examined, entries } => {
                    self.frames.push(ProjectFrame {
                        directory: root,
                        relative: String::new(),
                        depth: 0,
                        pending_children: Vec::new(),
                    });
                    Ok(Some(ProjectWalkStep::Directory {
                        relative: String::new(),
                        depth: 0,
                        examined,
                        entries,
                    }))
                }
                ScanDirOutcome::BudgetExhausted => Ok(Some(ProjectWalkStep::BudgetExhausted)),
                ScanDirOutcome::Error(errno) => Err(io::Error::from_raw_os_error(errno as i32)),
            };
        }

        loop {
            let Some(parent) = self.frames.last_mut() else {
                return Ok(None);
            };
            let Some(child) = parent.pending_children.pop() else {
                self.frames.pop();
                continue;
            };
            let Ok(mut child_dir) =
                open_child_directory(parent.directory.as_raw_fd(), child.name.as_bytes())
            else {
                continue;
            };
            let Ok(opened_stat) = fstat(child_dir.as_raw_fd()) else {
                continue;
            };
            if file_identity(&opened_stat) != (child.device, child.inode) {
                continue;
            }
            let relative = if parent.relative.is_empty() {
                child.name
            } else {
                format!("{}/{}", parent.relative, child.name)
            };
            let depth = parent.depth + 1;
            match scan_directory(&mut child_dir, max_examined, &self.ignored_dirs) {
                ScanDirOutcome::Ok { examined, entries } => {
                    self.frames.push(ProjectFrame {
                        directory: child_dir,
                        relative: relative.clone(),
                        depth,
                        pending_children: Vec::new(),
                    });
                    return Ok(Some(ProjectWalkStep::Directory {
                        relative,
                        depth,
                        examined,
                        entries,
                    }));
                }
                ScanDirOutcome::BudgetExhausted => {
                    return Ok(Some(ProjectWalkStep::BudgetExhausted));
                }
                ScanDirOutcome::Error(_) => continue,
            }
        }
    }

    /// Schedules eligible subdirectories of the most recently returned directory for
    /// depth-first traversal in the given order.
    pub fn descend(&mut self, children: Vec<(String, u64, u64)>) {
        if let Some(frame) = self.frames.last_mut() {
            frame.pending_children = children
                .into_iter()
                .rev()
                .map(|(name, device, inode)| PendingChild {
                    name,
                    device,
                    inode,
                })
                .collect();
        }
    }

    /// Returns whether the root or any scheduled subdirectory still awaits scanning.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.root.is_some()
            || self
                .frames
                .iter()
                .any(|frame| !frame.pending_children.is_empty())
    }
}

enum ScanDirOutcome {
    Ok {
        examined: usize,
        entries: Vec<ProjectDirEntry>,
    },
    BudgetExhausted,
    Error(Errno),
}

fn scan_directory(
    directory: &mut Dir,
    max_examined: usize,
    ignored_dirs: &HashSet<String>,
) -> ScanDirOutcome {
    if max_examined == 0 {
        return ScanDirOutcome::BudgetExhausted;
    }
    let mut examined = 0;
    let mut names = Vec::new();
    for entry in directory.iter() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(errno) => return ScanDirOutcome::Error(errno),
        };
        let raw = entry.file_name().to_bytes();
        if raw == b"." || raw == b".." {
            continue;
        }
        examined += 1;
        // Match Python's `budget.remaining <= 0` check at the start of every iteration:
        // hitting the budget omits the entire directory rather than returning a prefix.
        if examined >= max_examined {
            return ScanDirOutcome::BudgetExhausted;
        }
        if let Some(name) = display_safe_component(raw) {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    let dir_fd = directory.as_raw_fd();
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let Ok(stat) = fstatat(Some(dir_fd), name.as_bytes(), AtFlags::AT_SYMLINK_NOFOLLOW) else {
            continue;
        };
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        let is_dir = kind == SFlag::S_IFDIR;
        if !is_dir && kind != SFlag::S_IFREG {
            continue;
        }
        if is_dir && name.is_ascii() && ignored_dirs.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let (device, inode) = file_identity(&stat);
        entries.push(ProjectDirEntry {
            name,
            is_dir,
            device,
            inode,
        });
    }
    ScanDirOutcome::Ok { examined, entries }
}

/// Validates one directory entry name against `wisp.project_files.PROJECT_PATH_PATTERN`.
fn display_safe_component(raw: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(raw).ok()?;
    if text.is_empty() || text == "." || text == ".." {
        return None;
    }
    let mut chars = 0;
    for ch in text.chars() {
        chars += 1;
        if chars > MAX_PROJECT_PATH_CHARS {
            return None;
        }
        if matches!(
            ch,
            '/' | '\\'
                | '\u{0000}'..='\u{001f}'
                | '\u{007f}'..='\u{009f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        ) {
            return None;
        }
    }
    Some(text)
}
