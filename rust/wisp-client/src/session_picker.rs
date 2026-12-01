//! Searchable persisted sessions; backend pages and painted identities are authoritative.

use tokio::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

use crate::reducer::{CatalogNavigation, SessionSummary};

pub const SESSION_PICKER_LIMIT: usize = 50;
pub const QUERY_BYTES: usize = 1024;
pub const DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionPicker {
    pub purpose: SessionPickerPurpose,
    sessions: Vec<SessionSummary>,
    selected_id: Option<String>,
    query: String,
    owner_id: Option<String>,
    navigation: CatalogNavigation,
    revision: u64,
    painted: Option<(u64, String)>,
    painted_revision: Option<u64>,
    inflight: Option<(String, u64)>,
    pending: Option<(Option<String>, Instant)>,
    page_cursor: Option<String>,
    error: Option<String>,
    pub selecting: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPickerPurpose {
    Resume,
    Share,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionPickerAction {
    None,
    Cancelled,
    Selected(String),
}

impl SessionPicker {
    pub fn new(mut sessions: Vec<SessionSummary>, selected_session_id: Option<&str>) -> Self {
        sessions.truncate(SESSION_PICKER_LIMIT);
        let selected_id = selected_session_id
            .filter(|id| sessions.iter().any(|s| s.session_id == *id))
            .map(str::to_owned)
            .or_else(|| sessions.first().map(|s| s.session_id.clone()));
        Self {
            purpose: SessionPickerPurpose::Resume,
            sessions,
            selected_id,
            query: String::new(),
            owner_id: None,
            navigation: CatalogNavigation::default(),
            revision: 0,
            painted: None,
            painted_revision: None,
            inflight: None,
            pending: None,
            page_cursor: None,
            error: None,
            selecting: false,
        }
    }

    pub fn loading() -> Self {
        let mut picker = Self::new(Vec::new(), None);
        picker.schedule(None, Duration::ZERO);
        picker
    }

    pub fn for_sharing() -> Self {
        Self {
            purpose: SessionPickerPurpose::Share,
            ..Self::loading()
        }
    }

    pub fn sessions(&self) -> &[SessionSummary] {
        &self.sessions
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn navigation(&self) -> &CatalogNavigation {
        &self.navigation
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn is_ready(&self) -> bool {
        self.pending.is_none() && self.inflight.is_none() && self.error.is_none() && !self.selecting
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected_id
            .as_ref()
            .and_then(|id| self.sessions.iter().position(|s| &s.session_id == id))
    }

    pub fn selected_summary(&self) -> Option<&SessionSummary> {
        self.selected().and_then(|index| self.sessions.get(index))
    }

    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.painted = None;
        self.painted_revision = None;
    }

    fn schedule(&mut self, cursor: Option<String>, delay: Duration) {
        self.invalidate();
        self.error = None;
        self.pending = Some((cursor, Instant::now() + delay));
    }

    pub fn request_deadline(&self) -> Option<Instant> {
        if self.inflight.is_some() || self.selecting {
            return None;
        }
        self.pending.as_ref().map(|(_, due)| *due)
    }

    pub fn request_due(&self) -> Option<(String, Option<String>)> {
        let (cursor, due) = self.pending.as_ref()?;
        (self.inflight.is_none() && !self.selecting && Instant::now() >= *due)
            .then(|| (self.query.clone(), cursor.clone()))
    }

    pub fn editing_identity(&self) -> Option<(String, String)> {
        self.owner_id
            .as_ref()
            .map(|id| (id.clone(), self.query.clone()))
    }

    pub fn started(&mut self, command_id: String) {
        self.owner_id.get_or_insert_with(|| command_id.clone());
        self.page_cursor = self.pending.take().and_then(|(cursor, _)| cursor);
        self.inflight = Some((command_id, self.revision));
    }

    fn settle(&mut self, command_id: &str) -> bool {
        let Some((id, revision)) = &self.inflight else {
            return false;
        };
        if id != command_id {
            return false;
        }
        let current = *revision == self.revision;
        self.inflight = None;
        current
    }

    pub fn loaded(
        &mut self,
        command_id: &str,
        mut sessions: Vec<SessionSummary>,
        navigation: CatalogNavigation,
        selected: Option<&str>,
    ) {
        if !self.settle(command_id) {
            return;
        }
        sessions.truncate(SESSION_PICKER_LIMIT);
        let preferred = self.selected_id.as_deref().or(selected);
        self.selected_id = preferred
            .filter(|id| sessions.iter().any(|s| s.session_id == *id))
            .map(str::to_owned)
            .or_else(|| sessions.first().map(|s| s.session_id.clone()));
        self.sessions = sessions;
        self.navigation = navigation;
        self.error = None;
        self.invalidate();
    }

    pub fn failed(&mut self, command_id: &str, error: String) {
        if self.settle(command_id) {
            self.error = Some(error);
            self.invalidate();
        }
    }

    pub fn selection_failed(&mut self, error: String) {
        self.selecting = false;
        self.error = Some(error);
        self.invalidate();
    }

    pub fn mark_rendered(&mut self) {
        if self.is_ready() {
            self.painted_revision = Some(self.revision);
            self.painted = self.selected_id.clone().map(|id| (self.revision, id));
        }
    }

    pub fn rendered_selection(&self) -> Option<&str> {
        self.painted
            .as_ref()
            .filter(|(revision, id)| {
                self.is_ready()
                    && *revision == self.revision
                    && self.selected_id.as_ref() == Some(id)
            })
            .map(|(_, id)| id.as_str())
    }

    pub fn insert_paste(&mut self, text: &str) {
        if self.selecting {
            return;
        }
        let mut changed = false;
        for ch in text.chars().filter(|c| !c.is_control()) {
            if self.query.len() + ch.len_utf8() > QUERY_BYTES {
                break;
            }
            self.query.push(ch);
            changed = true;
        }
        if changed {
            self.schedule(None, DEBOUNCE);
        }
    }

    pub fn backspace(&mut self) {
        if self.selecting {
            return;
        }
        if let Some((index, _)) = self.query.grapheme_indices(true).next_back() {
            self.query.truncate(index);
            self.schedule(None, DEBOUNCE);
        }
    }

    pub fn clear_query(&mut self) {
        if self.selecting {
            return;
        }
        self.query.clear();
        self.schedule(None, DEBOUNCE);
    }

    pub fn refresh(&mut self) {
        if !self.selecting {
            self.schedule(None, Duration::ZERO);
        }
    }

    pub fn retry(&mut self) {
        if !self.selecting {
            self.schedule(self.page_cursor.clone(), Duration::ZERO);
        }
    }

    pub fn previous_page(&mut self) {
        if self.is_ready()
            && let Some(cursor) = self.navigation.previous_cursor.clone()
        {
            self.schedule(Some(cursor), Duration::ZERO);
        }
    }

    pub fn next_page(&mut self) {
        if self.is_ready()
            && let Some(cursor) = self.navigation.next_cursor.clone()
        {
            self.schedule(Some(cursor), Duration::ZERO);
        }
    }

    pub fn move_by(&mut self, delta: isize) {
        if !self.is_ready() {
            return;
        }
        let current = self.selected().unwrap_or(0) as isize;
        let last = self.sessions.len().saturating_sub(1) as isize;
        let index = current.saturating_add(delta).clamp(0, last) as usize;
        self.select_index(index);
    }

    pub fn select_first(&mut self) {
        if self.is_ready() {
            self.select_index(0);
        }
    }

    pub fn select_last(&mut self) {
        if self.is_ready() {
            let last = self.sessions.len().saturating_sub(1);
            self.select_index(last);
        }
    }

    fn select_index(&mut self, index: usize) {
        if let Some(session) = self.sessions.get(index) {
            if self.selected_id.as_ref() != Some(&session.session_id) {
                self.selected_id = Some(session.session_id.clone());
                self.painted = None;
            }
        }
    }

    pub fn select_mouse(&mut self, index: usize) -> bool {
        if !self.is_ready()
            || self.painted_revision != Some(self.revision)
            || index >= self.sessions.len()
        {
            return false;
        }
        self.select_index(index);
        true
    }

    pub fn confirm(&self) -> SessionPickerAction {
        if self.selecting {
            return SessionPickerAction::None;
        }
        self.rendered_selection()
            .map(|id| SessionPickerAction::Selected(id.into()))
            .unwrap_or(SessionPickerAction::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str) -> SessionSummary {
        SessionSummary {
            session_id: id.into(),
            session_path: format!("/{id}"),
            name: Some("duplicate".into()),
            updated_at: "today".into(),
            entry_count: 1,
        }
    }

    #[test]
    fn activation_requires_painted_identity() {
        let mut p = SessionPicker::new(vec![summary("one"), summary("two")], None);
        assert_eq!(p.confirm(), SessionPickerAction::None);
        p.mark_rendered();
        assert_eq!(p.confirm(), SessionPickerAction::Selected("one".into()));
        p.move_by(1);
        assert_eq!(p.confirm(), SessionPickerAction::None);
        p.mark_rendered();
        assert_eq!(p.confirm(), SessionPickerAction::Selected("two".into()));
    }

    #[test]
    fn superseded_query_and_stale_mouse_cannot_activate() {
        let mut p = SessionPicker::loading();
        p.started("old".into());
        p.insert_paste("new");
        p.loaded(
            "old",
            vec![summary("wrong")],
            CatalogNavigation::default(),
            None,
        );
        assert!(p.sessions().is_empty());
        assert!(p.inflight.is_none());
        assert!(p.pending.is_some());
        assert!(!p.select_mouse(0));
        p.started("new".into());
        p.loaded(
            "old",
            vec![summary("wrong")],
            CatalogNavigation::default(),
            None,
        );
        assert!(p.inflight.is_some());
        p.loaded(
            "new",
            vec![summary("right")],
            CatalogNavigation::default(),
            None,
        );
        assert!(!p.select_mouse(0));
        p.mark_rendered();
        assert!(p.select_mouse(0));
    }

    #[test]
    fn failed_page_keeps_query_and_retry_boundary() {
        let mut p = SessionPicker::new(vec![summary("one")], None);
        p.navigation.next_cursor = Some("next".into());
        p.next_page();
        assert_eq!(p.request_due(), Some((String::new(), Some("next".into()))));
        p.started("request".into());
        p.failed("request", "failed".into());
        assert_eq!(p.sessions()[0].session_id, "one");
        p.retry();
        assert_eq!(p.request_due(), Some((String::new(), Some("next".into()))));
    }

    #[test]
    fn paste_is_bounded_and_backspace_removes_a_grapheme() {
        let mut p = SessionPicker::new(vec![], None);
        p.insert_paste("e\u{301}");
        p.backspace();
        assert!(p.query().is_empty());
        p.insert_paste(&"界".repeat(2000));
        assert!(p.query().len() <= QUERY_BYTES);
        assert!(!p.query().contains('\n'));
    }
}
