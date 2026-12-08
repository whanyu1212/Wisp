//! Lexically verified directory stepper for `wisp.project_files`.
//!
//! Opens every directory lexically from `/` with `O_NOFOLLOW`, verifies each
//! directory's `(st_dev, st_ino)` before and after enumeration plus each entry's
//! lexical `lstat` identity, counts every raw entry against the caller's global
//! examination budget, filters non-display-safe names and ASCII `IGNORED_DIRS`,
//! and returns one directory at a time so Python retains `ToolContext.protected_paths`,
//! progress, timeout, and cancellation policy.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Component, Path, PathBuf};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, FcntlArg, OFlag, fcntl, open, openat};
use nix::sys::stat::{Mode, SFlag, fstat, fstatat, lstat};
use nix::unistd::close;

use crate::walk::file_identity;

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

/// A lexically verified directory stepper driven by Python policy.
#[derive(Debug)]
pub struct ProjectWalk {
    root: Option<Dir>,
    root_path: PathBuf,
    root_components: Vec<OsString>,
    ignored_dirs: HashSet<String>,
    frames: Vec<ProjectFrame>,
}

#[derive(Debug)]
struct ProjectFrame {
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

struct GuardedFd(RawFd);

impl Drop for GuardedFd {
    fn drop(&mut self) {
        let _ = close(self.0);
    }
}

impl ProjectWalk {
    /// Starts a walk at the already-authorized `root` directory descriptor and its
    /// absolute lexical path `root_path`.
    ///
    /// Duplicates `root` with `F_DUPFD_CLOEXEC`, so the caller still owns and closes
    /// `root`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `root_path` is not a normalized absolute path, or if
    /// duplicating `root` or wrapping it as a `Dir` fails.
    pub fn new(root: RawFd, root_path: PathBuf, ignored_dirs: HashSet<String>) -> io::Result<Self> {
        let root_components = parse_absolute_components(&root_path)?;
        let duplicate = fcntl(root, FcntlArg::F_DUPFD_CLOEXEC(0))?;
        let root = Dir::from_fd(duplicate)?;
        Ok(Self {
            root: Some(root),
            root_path,
            root_components,
            ignored_dirs,
            frames: Vec::new(),
        })
    }

    /// Scans the next directory on the active DFS stack, or returns `None` when done.
    ///
    /// Every directory is verified by reopening its lexical path from `/` with
    /// `O_NOFOLLOW` and confirming its `(st_dev, st_ino)` before returning entries.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only when listing or verifying the root directory fails.
    /// Unreadable or replaced subdirectories are skipped silently.
    pub fn next_directory(&mut self, max_examined: usize) -> io::Result<Option<ProjectWalkStep>> {
        if let Some(mut root) = self.root.take() {
            let opened_stat = fstat(root.as_raw_fd())
                .map_err(|errno| io::Error::from_raw_os_error(errno as i32))?;
            let opened_identity = file_identity(&opened_stat);
            return match scan_directory(
                &mut root,
                &self.root_path,
                max_examined,
                &self.ignored_dirs,
            ) {
                ScanDirOutcome::Ok { examined, entries } => {
                    if verify_lexical_directory(&self.root_components, "", opened_identity).is_err()
                    {
                        return Err(io::Error::other(
                            "Project directory changed during discovery",
                        ));
                    }
                    self.frames.push(ProjectFrame {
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

        let mut remaining = max_examined;
        let mut skipped_examined = 0usize;
        loop {
            let Some(parent) = self.frames.last_mut() else {
                return Ok(None);
            };
            let Some(child) = parent.pending_children.pop() else {
                self.frames.pop();
                continue;
            };
            let relative = if parent.relative.is_empty() {
                child.name
            } else {
                format!("{}/{}", parent.relative, child.name)
            };
            let depth = parent.depth + 1;
            let Ok(mut child_dir) = open_lexical_directory(&self.root_components, &relative) else {
                continue;
            };
            let Ok(opened_stat) = fstat(child_dir.as_raw_fd()) else {
                continue;
            };
            let opened_identity = file_identity(&opened_stat);
            if opened_identity != (child.device, child.inode) {
                continue;
            }
            let lexical_path = self.root_path.join(&relative);
            match scan_directory(&mut child_dir, &lexical_path, remaining, &self.ignored_dirs) {
                ScanDirOutcome::Ok { examined, entries } => {
                    if verify_lexical_directory(&self.root_components, &relative, opened_identity)
                        .is_err()
                    {
                        remaining = remaining.saturating_sub(examined);
                        skipped_examined = skipped_examined.saturating_add(examined);
                        continue;
                    }
                    self.frames.push(ProjectFrame {
                        relative: relative.clone(),
                        depth,
                        pending_children: Vec::new(),
                    });
                    return Ok(Some(ProjectWalkStep::Directory {
                        relative,
                        depth,
                        examined: skipped_examined.saturating_add(examined),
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

fn parse_absolute_components(path: &Path) -> io::Result<Vec<OsString>> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "root_path must be absolute",
        ));
    }
    let mut parts = Vec::new();
    for component in components {
        match component {
            Component::Normal(name) => parts.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "root_path must be normalized",
                ));
            }
        }
    }
    Ok(parts)
}

fn directory_open_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

fn traversal_open_flags() -> OFlag {
    #[cfg(target_os = "linux")]
    {
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
    }
    #[cfg(target_os = "macos")]
    {
        // macOS has no O_PATH; O_EXEC (0x4000_0000) | O_DIRECTORY is O_SEARCH,
        // opening ancestor directories for traversal without requiring read permission.
        OFlag::from_bits_retain(0x4000_0000)
            | OFlag::O_DIRECTORY
            | OFlag::O_NOFOLLOW
            | OFlag::O_CLOEXEC
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        directory_open_flags()
    }
}

fn open_lexical_directory(root_components: &[OsString], relative: &str) -> Result<Dir, Errno> {
    let relative_parts: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let total = root_components.len() + relative_parts.len();
    if total == 0 {
        let fd = open("/", directory_open_flags(), Mode::empty())?;
        return Dir::from_fd(fd).inspect_err(|_| {
            let _ = close(fd);
        });
    }

    let mut current = GuardedFd(open("/", traversal_open_flags(), Mode::empty())?);
    let mut index = 0usize;
    for part in root_components {
        index += 1;
        if index == total {
            let fd = openat(
                Some(current.0),
                part.as_os_str(),
                directory_open_flags(),
                Mode::empty(),
            )?;
            return Dir::from_fd(fd).inspect_err(|_| {
                let _ = close(fd);
            });
        }
        let next = openat(
            Some(current.0),
            part.as_os_str(),
            traversal_open_flags(),
            Mode::empty(),
        )?;
        current = GuardedFd(next);
    }
    for part in relative_parts {
        index += 1;
        if index == total {
            let fd = openat(Some(current.0), part, directory_open_flags(), Mode::empty())?;
            return Dir::from_fd(fd).inspect_err(|_| {
                let _ = close(fd);
            });
        }
        let next = openat(Some(current.0), part, traversal_open_flags(), Mode::empty())?;
        current = GuardedFd(next);
    }
    Err(Errno::ENOENT)
}

fn verify_lexical_directory(
    root_components: &[OsString],
    relative: &str,
    expected: (u64, u64),
) -> Result<(), Errno> {
    let reopened = open_lexical_directory(root_components, relative)?;
    let reopened_stat = fstat(reopened.as_raw_fd())?;
    if file_identity(&reopened_stat) != expected {
        return Err(Errno::ENOENT);
    }
    Ok(())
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
    lexical_dir: &Path,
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
    let mut candidate_path = lexical_dir.to_path_buf();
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
        // Confirm the lexical path still denotes this entry before exposing metadata.
        candidate_path.push(&name);
        let lexical = lstat(&candidate_path);
        candidate_path.pop();
        let Ok(lexical_stat) = lexical else {
            continue;
        };
        if file_identity(&lexical_stat) != (device, inode) {
            continue;
        }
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
