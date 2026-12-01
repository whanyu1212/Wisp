//! Bounded session-tree picker state machine with cursor pagination.

use std::collections::{HashSet, VecDeque};

use crate::reducer::{
    SESSION_TREE_RETAINED_LIMIT, SessionTreeNode, SessionTreePage, SessionTreeView,
};

pub const PAGE_STEP: usize = 10;
const RETAINED_PAGE_LIMIT: usize = 2;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTreePicker {
    view: SessionTreeView,
    pages: VecDeque<SessionTreePage>,
    selected: Option<usize>,
    earlier_nodes_omitted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionTreePickerAction {
    None,
    Cancelled,
    Navigate(String),
    Fork(String),
    ForkUnavailable,
    LoadNext(String),
}

impl SessionTreePicker {
    pub fn new(page: SessionTreePage, view: SessionTreeView) -> Self {
        let selected = (!page.nodes.is_empty()).then_some(0);
        Self {
            view,
            pages: VecDeque::from([page]),
            selected,
            earlier_nodes_omitted: false,
        }
    }

    pub fn view(&self) -> SessionTreeView {
        self.view
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn earlier_nodes_omitted(&self) -> bool {
        self.earlier_nodes_omitted
    }

    pub fn active_leaf_id(&self) -> Option<&str> {
        self.pages
            .back()
            .and_then(|page| page.active_leaf_id.as_deref())
    }

    pub fn append(&mut self, page: SessionTreePage) -> Result<(), &'static str> {
        let Some(first) = self.pages.front() else {
            *self = Self::new(page, self.view);
            return Ok(());
        };
        if first.session != page.session
            || first.active_leaf_id != page.active_leaf_id
            || first.total_node_count != page.total_node_count
        {
            return Err("Session tree page changed scope while paging; kept the current rows.");
        }
        let retained_ids = self
            .pages
            .iter()
            .flat_map(|page| page.nodes.iter().map(|node| node.entry_id.as_str()))
            .collect::<HashSet<_>>();
        if page
            .nodes
            .iter()
            .any(|node| retained_ids.contains(node.entry_id.as_str()))
        {
            return Err("Session tree page repeated an existing node; kept the current rows.");
        }

        let mut selected = self.node_count();
        self.pages.push_back(page);
        while self.pages.len() > RETAINED_PAGE_LIMIT
            || self.node_count() > SESSION_TREE_RETAINED_LIMIT
        {
            let removed = self
                .pages
                .pop_front()
                .map(|page| page.nodes.len())
                .unwrap_or(0);
            selected = selected.saturating_sub(removed);
            self.earlier_nodes_omitted = true;
        }
        self.selected = self
            .node_count()
            .checked_sub(1)
            .map(|max| selected.min(max));
        Ok(())
    }

    pub fn rewind_source_leaf(&self) -> Option<&str> {
        if self.view != SessionTreeView::Prompts {
            return None;
        }
        self.pages.front()?.active_leaf_id.as_deref()
    }

    pub fn at_page_end(&self) -> bool {
        self.selected == self.node_count().checked_sub(1)
    }

    pub fn move_by(&mut self, delta: isize) {
        let Some(selected) = self.selected else {
            return;
        };
        let maximum = self.node_count().saturating_sub(1) as isize;
        self.selected = Some((selected as isize).saturating_add(delta).clamp(0, maximum) as usize);
    }

    pub fn select_first(&mut self) {
        self.selected = (self.node_count() > 0).then_some(0);
    }

    pub fn select_last(&mut self) {
        self.selected = self.node_count().checked_sub(1);
    }

    pub fn select_mouse(&mut self, index: usize) -> bool {
        if index >= self.node_count() {
            return false;
        }
        self.selected = Some(index);
        true
    }

    pub fn page_down(&mut self) -> SessionTreePickerAction {
        if self.at_page_end() {
            return self
                .pages
                .back()
                .and_then(|page| page.next_after_entry_id.clone())
                .map(SessionTreePickerAction::LoadNext)
                .unwrap_or(SessionTreePickerAction::None);
        }
        self.move_by(PAGE_STEP as isize);
        SessionTreePickerAction::None
    }

    pub fn confirm(&self) -> SessionTreePickerAction {
        if self.view == SessionTreeView::Prompts {
            self.selected_node()
                .filter(|node| node.is_user_prompt())
                .map(|node| SessionTreePickerAction::Fork(node.entry_id.clone()))
                .unwrap_or(SessionTreePickerAction::None)
        } else {
            self.selected_node()
                .map(|node| SessionTreePickerAction::Navigate(node.entry_id.clone()))
                .unwrap_or(SessionTreePickerAction::None)
        }
    }

    pub fn fork_selected(&self) -> SessionTreePickerAction {
        if self.view != SessionTreeView::Tree {
            return SessionTreePickerAction::None;
        }
        self.selected_node()
            .filter(|node| node.is_user_prompt())
            .map(|node| SessionTreePickerAction::Fork(node.entry_id.clone()))
            .unwrap_or(SessionTreePickerAction::ForkUnavailable)
    }

    pub fn node_count(&self) -> usize {
        self.pages.iter().map(|page| page.nodes.len()).sum()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &SessionTreeNode> {
        self.pages.iter().flat_map(|page| page.nodes.iter())
    }

    pub fn selected_node(&self) -> Option<&SessionTreeNode> {
        self.selected
            .and_then(|selected| self.nodes().nth(selected))
    }
}

pub fn compact_id(value: &str) -> String {
    const KEEP: usize = 12;
    let count = value.chars().count();
    if count <= KEEP {
        return value.into();
    }
    let head = value.chars().take(5).collect::<String>();
    let tail = value.chars().skip(count - 6).collect::<String>();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{SessionIdentity, SessionTreeNodeKind};

    fn page(start: usize, count: usize, truncated: bool) -> SessionTreePage {
        let nodes = (start..start + count)
            .map(|index| SessionTreeNode {
                entry_id: format!("entry-{index}"),
                parent_id: index.checked_sub(1).map(|parent| format!("entry-{parent}")),
                created_at: "2026-01-02T03:04:05Z".into(),
                kind: SessionTreeNodeKind::Message,
                role: Some(if index % 2 == 0 { "user" } else { "assistant" }.into()),
                preview: format!("node {index}"),
                preview_truncated: false,
            })
            .collect::<Vec<_>>();
        SessionTreePage {
            session: Some(SessionIdentity {
                session_id: "session-1".into(),
                session_path: "session-1.jsonl".into(),
                session_name: None,
            }),
            active_leaf_id: Some("entry-399".into()),
            total_node_count: 600,
            next_after_entry_id: truncated
                .then(|| (start + count).checked_sub(1))
                .flatten()
                .map(|last| format!("entry-{last}")),
            nodes,
            truncated,
        }
    }

    #[test]
    fn pages_evict_whole_oldest_page_and_reject_duplicates() {
        let mut picker = SessionTreePicker::new(page(0, 200, true), SessionTreeView::Tree);
        picker.append(page(200, 200, true)).unwrap();
        picker.append(page(400, 200, false)).unwrap();
        assert!(picker.earlier_nodes_omitted());
        assert_eq!(picker.node_count(), 400);
        assert!(picker.append(page(400, 1, false)).is_err());
    }

    #[test]
    fn only_user_messages_can_fork() {
        let mut picker = SessionTreePicker::new(page(0, 2, false), SessionTreeView::Tree);
        assert_eq!(
            picker.fork_selected(),
            SessionTreePickerAction::Fork("entry-0".into())
        );
        picker.move_by(1);
        assert_eq!(
            picker.fork_selected(),
            SessionTreePickerAction::ForkUnavailable
        );
    }

    #[test]
    fn paging_and_navigation_clamp_without_rendering() {
        let mut picker = SessionTreePicker::new(page(0, 30, true), SessionTreeView::Tree);
        picker.move_by(PAGE_STEP as isize);
        assert_eq!(picker.selected(), Some(PAGE_STEP));
        picker.move_by(-(PAGE_STEP as isize));
        assert_eq!(picker.selected(), Some(0));
        picker.select_last();
        assert_eq!(picker.selected(), Some(29));
        assert_eq!(
            picker.page_down(),
            SessionTreePickerAction::LoadNext("entry-29".into())
        );
        picker.select_first();
        assert_eq!(picker.selected(), Some(0));
    }

    #[test]
    fn appending_empty_or_overlimit_page_leaving_zero_nodes_does_not_underflow() {
        let mut empty = SessionTreePicker::new(page(0, 0, true), SessionTreeView::Tree);
        empty.append(page(0, 0, false)).unwrap();
        assert_eq!(empty.selected(), None);

        let mut overflowing = SessionTreePicker::new(page(0, 1, true), SessionTreeView::Tree);
        overflowing
            .append(page(1, SESSION_TREE_RETAINED_LIMIT + 1, false))
            .unwrap();
        assert_eq!(overflowing.node_count(), 0);
        assert_eq!(overflowing.selected(), None);
        assert!(overflowing.earlier_nodes_omitted());
    }
}
