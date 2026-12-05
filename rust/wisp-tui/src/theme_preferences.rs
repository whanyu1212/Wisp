//! Bounded, presentation-only state compatible with Textual's ~/.wisp/tui.json.

use crate::{
    startup_logo::LogoChoice,
    theme::{self, Theme},
    transcript_view::Verbosity,
};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_PREFERENCE_BYTES: usize = 64 * 1024;
const SIDE_PANEL_WIDTH_KEY: &str = "side_panel_width";
const MAX_SAVED_SIDE_PANEL_WIDTH: u16 = 400;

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
        self.select(if self.active.dark {
            theme::paper_theme()
        } else {
            self.last_dark
        });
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
            .unwrap_or(LogoChoice::Random)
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
            .unwrap_or(Verbosity::Medium)
    }

    pub fn load_side_panel_width(&self) -> Option<u16> {
        self.read_document()
            .ok()
            .and_then(|document| {
                document
                    .get(SIDE_PANEL_WIDTH_KEY)
                    .and_then(|value| serde_json::from_str::<u16>(value.get()).ok())
            })
            .filter(|width| {
                (crate::side_panel::PANEL_WIDTH..=MAX_SAVED_SIDE_PANEL_WIDTH).contains(width)
            })
    }

    /// Missing or malformed JSON is repairable, but unreadable/non-UTF-8/oversized
    /// documents are never replaced: their unrelated preferences are unknown.
    /// Unowned values stay raw so Python-sized integers and decimal precision
    /// survive without passing through serde_json::Value's numeric representation.
    fn read_document(&self) -> io::Result<BTreeMap<String, Box<RawValue>>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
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
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| io::Error::other("theme preferences are not UTF-8"))?;
        Ok(serde_json::from_str(text).unwrap_or_default())
    }

    pub fn save(&self, selection: ThemeSelection) -> io::Result<()> {
        let mut document = self.read_document()?;
        document.insert("theme".into(), to_raw_value(&selection.active.name)?);
        document.insert(
            "last_dark_theme".into(),
            to_raw_value(&selection.last_dark.name)?,
        );
        self.write_document(&document)
    }

    pub fn save_logo(&self, choice: LogoChoice) -> io::Result<()> {
        let mut document = self.read_document()?;
        document.insert("startup_logo".into(), to_raw_value(choice.name())?);
        self.write_document(&document)
    }

    pub fn save_verbosity(&self, verbosity: Verbosity) -> io::Result<()> {
        let mut document = self.read_document()?;
        document.insert("verbosity".into(), to_raw_value(verbosity.name())?);
        self.write_document(&document)
    }

    pub fn save_side_panel_width(&self, width: Option<u16>) -> io::Result<()> {
        if let Some(w) = width
            && !(crate::side_panel::PANEL_WIDTH..=MAX_SAVED_SIDE_PANEL_WIDTH).contains(&w)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("side_panel_width {w} out of range"),
            ));
        }
        let mut document = self.read_document()?;
        match width {
            Some(w) => {
                document.insert(SIDE_PANEL_WIDTH_KEY.into(), to_raw_value(&w)?);
            }
            None => {
                document.remove(SIDE_PANEL_WIDTH_KEY);
            }
        }
        self.write_document(&document)
    }

    fn write_document(&self, document: &BTreeMap<String, Box<RawValue>>) -> io::Result<()> {
        let mut bytes = serde_json::to_vec_pretty(&document)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_PREFERENCE_BYTES {
            return Err(io::Error::other("theme preferences exceed the write limit"));
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("missing preference directory"))?;
        fs::create_dir_all(parent)?;
        let mut staged = StagedPreference::create(parent.to_path_buf())?;
        staged.file.write_all(&bytes)?;
        staged.file.sync_all()?;
        fs::rename(&staged.path, &self.path)?;
        Ok(())
    }
}

struct StagedPreference {
    path: PathBuf,
    file: File,
}

impl StagedPreference {
    fn create(parent: PathBuf) -> io::Result<Self> {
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
