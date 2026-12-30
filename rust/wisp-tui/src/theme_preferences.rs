//! Bounded, presentation-only state compatible with Textual's ~/.wisp/tui.json.

use crate::{
    startup_logo::LogoChoice,
    theme::{self, Theme},
    transcript_view::Verbosity,
};
use nix::fcntl::{Flock, FlockArg};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const MAX_SAVE_ATTEMPTS: usize = 8;
const MAX_PREFERENCE_BYTES: usize = 64 * 1024;
const SIDE_PANEL_WIDTH_KEY: &str = "side_panel_width";
const SIDE_PANEL_SECTIONS_KEY: &str = "side_panel_sections";
type Document = BTreeMap<String, Box<RawValue>>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct ThemeSelection {
    pub active: &'static Theme,
    pub last_dark: &'static Theme,
}

impl Default for ThemeSelection {
    fn default() -> Self {
        Self {
            active: theme::default_theme(),
            last_dark: theme::default_theme(),
        }
    }
}

impl ThemeSelection {
    pub fn select(&mut self, theme: &'static Theme) {
        self.active = theme;
        if theme.dark {
            self.last_dark = theme;
        }
    }

    pub fn toggle(&mut self) {
        self.select(self.active.in_mode(!self.active.dark));
    }
}

#[derive(Debug)]
pub(crate) struct ThemePreferences {
    path: PathBuf,
}

impl ThemePreferences {
    pub fn from_environment() -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        // Never interpret a missing/relative home as project-local preferences.
        home.is_absolute()
            .then(|| Self::at(home.join(".wisp/tui.json")))
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load(&self) -> ThemeSelection {
        let Ok(document) = self.read_document() else {
            return ThemeSelection::default();
        };
        let active = document
            .get("theme")
            .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
            .and_then(|name| theme::named(&name))
            .unwrap_or_else(theme::default_theme);
        let last_dark = document
            .get("last_dark_theme")
            .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
            .and_then(|name| theme::named(&name))
            .filter(|theme| theme.dark)
            .unwrap_or_else(|| {
                if active.dark {
                    active
                } else {
                    theme::default_theme()
                }
            });
        ThemeSelection { active, last_dark }
    }

    pub fn load_logo(&self) -> LogoChoice {
        self.read_document()
            .ok()
            .and_then(|document| {
                document
                    .get("startup_logo")
                    .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
            })
            .and_then(|name| LogoChoice::resolve(&name))
            .unwrap_or_default()
    }

    pub fn load_verbosity(&self) -> Verbosity {
        self.read_document()
            .ok()
            .and_then(|document| {
                document
                    .get("verbosity")
                    .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
            })
            .and_then(|name| Verbosity::resolve(&name))
            .unwrap_or_default()
    }

    pub fn load_side_panel_sections(&self) -> BTreeMap<String, bool> {
        self.read_document()
            .ok()
            .and_then(|doc| {
                serde_json::from_str::<Document>(doc.get(SIDE_PANEL_SECTIONS_KEY)?.get()).ok()
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, value)| Some((key, serde_json::from_str(value.get()).ok()?)))
            .collect()
    }

    /// Merge just the changed section so other sessions' choices survive.
    pub fn save_side_panel_section(&self, section: &str, open: bool) -> io::Result<()> {
        self.update(|document| {
            let mut sections: Document = document
                .get(SIDE_PANEL_SECTIONS_KEY)
                .and_then(|value| serde_json::from_str(value.get()).ok())
                .unwrap_or_default();
            sections.insert(section.to_owned(), to_raw_value(&open)?);
            document.insert(SIDE_PANEL_SECTIONS_KEY.into(), to_raw_value(&sections)?);
            Ok(())
        })
    }

    pub fn load_side_panel_width(&self) -> Option<u16> {
        self.read_document()
            .ok()
            .and_then(|document| {
                document
                    .get(SIDE_PANEL_WIDTH_KEY)
                    .and_then(|value| serde_json::from_str::<u16>(value.get()).ok())
            })
            .filter(|width| *width >= crate::side_panel::PANEL_WIDTH)
    }

    /// Missing or malformed JSON is repairable, but unreadable/non-UTF-8/oversized
    /// documents are never replaced: their unrelated preferences are unknown.
    /// Unowned values stay raw so Python-sized integers and decimal precision
    /// survive without passing through serde_json::Value's numeric representation.
    fn read_document(&self) -> io::Result<Document> {
        Ok(serde_json::from_str(&self.read_snapshot()?).unwrap_or_default())
    }

    fn read_snapshot(&self) -> io::Result<String> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("theme preferences are not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take((MAX_PREFERENCE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_PREFERENCE_BYTES {
            return Err(io::Error::other("theme preferences exceed the read limit"));
        }
        String::from_utf8(bytes).map_err(|_| io::Error::other("theme preferences are not UTF-8"))
    }

    pub fn save(&self, selection: ThemeSelection) -> io::Result<()> {
        self.update(|document| {
            document.insert("theme".into(), to_raw_value(&selection.active.name)?);
            document.insert(
                "last_dark_theme".into(),
                to_raw_value(&selection.last_dark.name)?,
            );
            Ok(())
        })
    }

    pub fn save_logo(&self, choice: LogoChoice) -> io::Result<()> {
        self.update(|document| {
            document.insert("startup_logo".into(), to_raw_value(choice.name())?);
            Ok(())
        })
    }

    pub fn save_verbosity(&self, verbosity: Verbosity) -> io::Result<()> {
        self.update(|document| {
            document.insert("verbosity".into(), to_raw_value(verbosity.name())?);
            Ok(())
        })
    }

    pub fn save_side_panel_width(&self, width: Option<u16>) -> io::Result<()> {
        if let Some(w) = width
            && w < crate::side_panel::PANEL_WIDTH
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "side_panel_width {w} below minimum {}",
                    crate::side_panel::PANEL_WIDTH
                ),
            ));
        }
        self.update(|document| {
            match width {
                Some(w) => {
                    document.insert(SIDE_PANEL_WIDTH_KEY.into(), to_raw_value(&w)?);
                }
                None => {
                    document.remove(SIDE_PANEL_WIDTH_KEY);
                }
            }
            Ok(())
        })
    }

    /// Apply a repeatable edit to the most recent preferences.
    fn update(&self, edit: impl Fn(&mut Document) -> io::Result<()>) -> io::Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("missing preference directory"))?;
        fs::create_dir_all(parent)?;
        // A slow disk sync must not consume another session's lock timeout.
        // All writers replace the file atomically, so compare the snapshot under
        // the stable directory lock before publishing the staged replacement.
        let mut lock_wait = Duration::from_millis(250);
        for _ in 0..MAX_SAVE_ATTEMPTS {
            let snapshot = self.read_snapshot()?;
            let mut document = serde_json::from_str(&snapshot).unwrap_or_default();
            edit(&mut document)?;
            let staged = StagedPreference::prepare(parent, &document)?;
            let _guard = lock_preferences(File::open(parent)?, &mut lock_wait)?;
            if self.read_snapshot()? == snapshot {
                return fs::rename(&staged.path, &self.path);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "theme preferences changed repeatedly during save",
        ))
    }
}

/// Briefly retry a concurrent save, but don't let a suspended writer freeze input.
fn lock_preferences(mut directory: File, remaining: &mut Duration) -> io::Result<Flock<File>> {
    let start = Instant::now();
    loop {
        match Flock::lock(directory, FlockArg::LockExclusiveNonblock) {
            Ok(guard) => {
                *remaining = remaining.saturating_sub(start.elapsed());
                return Ok(guard);
            }
            Err((file, nix::errno::Errno::EAGAIN)) if start.elapsed() < *remaining => {
                directory = file;
                std::thread::sleep(Duration::from_millis(2));
            }
            Err((_, error)) => return Err(error.into()),
        }
    }
}

struct StagedPreference {
    path: PathBuf,
    file: File,
}

impl StagedPreference {
    fn prepare(parent: &Path, document: &Document) -> io::Result<Self> {
        let mut bytes = serde_json::to_vec_pretty(document)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_PREFERENCE_BYTES {
            return Err(io::Error::other("theme preferences exceed the write limit"));
        }
        let mut staged = Self::create(parent)?;
        staged.file.write_all(&bytes)?;
        staged.file.sync_all()?;
        Ok(staged)
    }

    fn create(parent: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..16 {
            let path = parent.join(format!(
                ".tui.json.{}.{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => return Ok(Self { path, file }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("could not stage theme preferences"))
    }
}

impl Drop for StagedPreference {
    fn drop(&mut self) {
        // Only our create_new-owned sibling is removed, never the existing document.
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme_tests::TestHome;
    use std::cell::Cell;

    #[test]
    fn held_directory_lock_prevents_replacement_and_cleans_up() {
        let home = TestHome::new();
        let store = ThemePreferences::at(home.path());
        store.save_side_panel_width(Some(58)).unwrap();
        let path = home.path();
        let parent = path.parent().unwrap();
        let _guard =
            Flock::lock(File::open(parent).unwrap(), FlockArg::LockExclusiveNonblock).unwrap();

        let error = store.save_side_panel_width(Some(60)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(store.load_side_panel_width(), Some(58));
        assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    }

    #[test]
    fn repeated_conflicts_preserve_the_latest_save_and_remove_staged_files() {
        let home = TestHome::new();
        let store = ThemePreferences::at(home.path());
        let other = ThemePreferences::at(home.path());
        let width = Cell::new(58);
        let error = store
            .update(|document| {
                document.insert("theme".into(), to_raw_value("pending")?);
                width.set(width.get() + 1);
                other.save_side_panel_width(Some(width.get()))
            })
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(store.load_side_panel_width(), Some(width.get()));
        assert!(!store.read_document().unwrap().contains_key("theme"));
        assert_eq!(
            fs::read_dir(home.path().parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn save_reapplies_edit_when_another_session_commits_during_preparation() {
        let home = TestHome::new();
        let store = ThemePreferences::at(home.path());
        let other = ThemePreferences::at(home.path());
        let first = Cell::new(true);
        store
            .update(|document| {
                document.insert(SIDE_PANEL_WIDTH_KEY.into(), to_raw_value(&58)?);
                if first.replace(false) {
                    other.save_side_panel_section("context", true)?;
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(store.load_side_panel_width(), Some(58));
        assert_eq!(store.load_side_panel_sections().get("context"), Some(&true));
        assert_eq!(
            fs::read_dir(home.path().parent().unwrap()).unwrap().count(),
            1
        );
    }
}
