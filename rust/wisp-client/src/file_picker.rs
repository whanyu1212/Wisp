//! Frontend-neutral `@` reference parsing, fuzzy scoring, and file picker state.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::Arc,
};
use wisp_protocol::events::{ProjectFileEntry, ProjectFileKind, ProjectFileSnapshot};

pub const RESULT_LIMIT: usize = 30;
pub const QUERY_BYTES_LIMIT: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileReference {
    pub range: Range<usize>,
    pub query: String,
    pub overlong: bool,
}

/// Find a reference on the cursor's line, including quoted paths and token suffixes.
pub fn reference(text: &str, cursor: usize, has_selection: bool) -> Option<FileReference> {
    if has_selection || cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let line_start = text[..cursor].rfind('\n').map_or(0, |offset| offset + 1);
    let line_end = text[cursor..]
        .find('\n')
        .map_or(text.len(), |offset| cursor + offset);
    let mut start = line_start;
    while start < cursor {
        let rest = &text[start..line_end];
        let first = rest.chars().next()?;
        if first.is_whitespace() {
            start += first.len_utf8();
            continue;
        }
        let is_reference = first == '@';
        let quoted = is_reference && rest.starts_with("@\"");
        let mut end = line_end;
        if quoted {
            let mut escaped = false;
            for (offset, character) in rest[2..].char_indices() {
                if character == '"' && !escaped {
                    end = start + 2 + offset + 1;
                    while end < line_end && !text[end..].starts_with(char::is_whitespace) {
                        end += text[end..].chars().next()?.len_utf8();
                    }
                    break;
                }
                escaped = character == '\\' && !escaped;
            }
        } else if let Some(offset) = rest.find(char::is_whitespace) {
            end = start + offset;
        }
        if is_reference && (start + 1..=end).contains(&cursor) {
            let prefix = &text[start + 1..cursor];
            if prefix.len() > QUERY_BYTES_LIMIT {
                return Some(FileReference {
                    range: start..end,
                    query: String::new(),
                    overlong: true,
                });
            }
            let query = if quoted && prefix.starts_with('"') {
                serde_json::from_str::<String>(prefix)
                    .or_else(|_| serde_json::from_str(&format!("{prefix}\"")))
                    .unwrap_or_else(|_| prefix[1..].to_owned())
            } else {
                prefix.to_owned()
            };
            return Some(FileReference {
                range: start..end,
                query,
                overlong: false,
            });
        }
        // A token after a closing quote without whitespace is not a fresh reference.
        start = end;
        while start < line_end && !text[start..].starts_with(char::is_whitespace) {
            start += text[start..].chars().next()?.len_utf8();
        }
    }
    None
}

pub fn format_reference(path: &str) -> String {
    if path
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\\') || c.is_control())
    {
        format!(
            "@{}",
            serde_json::to_string(path).expect("string serialization")
        )
    } else {
        format!("@{path}")
    }
}

/// The same directory spelling is used for matching, display, and insertion.
pub fn entry_path(entry: &ProjectFileEntry) -> Cow<'_, str> {
    if entry.kind == ProjectFileKind::Directory {
        Cow::Owned(format!("{}/", entry.path))
    } else {
        Cow::Borrowed(&entry.path)
    }
}

/// Linear smart-case subsequence scoring; prefer runs, boundaries, and basenames.
/// Unlike exhaustive alignments, work stays proportional to the bounded snapshot.
pub fn score(path: &str, query: &str, sensitive: bool) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let haystack = if sensitive {
        path.to_owned()
    } else {
        path.to_lowercase()
    };
    let mut query = query.chars();
    let mut wanted = query.next()?;
    let basename = haystack.rfind('/').map_or(0, |offset| offset + 1);
    let mut previous = '/';
    let mut consecutive = 0;
    let mut score = 0;
    for (offset, character) in haystack.char_indices() {
        if character == wanted {
            consecutive += 1;
            score += 8 * consecutive;
            if "/_-. ".contains(previous) {
                score += 12;
            }
            if offset >= basename {
                score += 6;
            }
            if let Some(next) = query.next() {
                wanted = next;
            } else {
                return Some(score);
            }
        } else {
            consecutive = 0;
        }
        previous = character;
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PickerAction {
    Ignored,
    Consumed,
    Replace(Range<usize>, String),
}

#[derive(Default)]
pub struct FilePicker {
    context: Option<FileReference>,
    dismissed: bool,
    snapshot: Option<Arc<ProjectFileSnapshot>>,
    tree: bool,
    parents: Vec<Option<usize>>,
    expanded: BTreeSet<usize>,
    rows: Vec<usize>,
    selected: usize,
    rendered: Option<usize>,
}

impl FilePicker {
    // The scheduler preserves this painted choice while draining a finite event prefix.
    pub fn rendered_selection(&self) -> Option<usize> {
        self.rendered
    }

    pub fn mark_rendered(&mut self, index: Option<usize>) {
        self.rendered = index;
    }

    pub fn is_open(&self) -> bool {
        self.context.is_some() && !self.dismissed
    }

    pub fn is_dismissed(&self) -> bool {
        self.dismissed
    }

    pub fn is_tree(&self) -> bool {
        self.tree
    }

    pub fn is_overlong(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|context| context.overlong)
    }

    pub fn has_context(&self) -> bool {
        self.context.is_some()
    }

    pub fn query(&self) -> Option<&str> {
        self.context.as_ref().map(|context| context.query.as_str())
    }

    pub fn rows(&self) -> &[usize] {
        &self.rows
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn snapshot(&self) -> Option<&Arc<ProjectFileSnapshot>> {
        self.snapshot.as_ref()
    }

    pub fn is_expanded(&self, index: usize) -> bool {
        self.expanded.contains(&index)
    }

    pub fn sync_text(&mut self, text: &str, cursor: usize, has_selection: bool) {
        let context = reference(text, cursor, has_selection);
        if self.context == context {
            return;
        }
        if self.context.is_none() {
            self.tree = false;
            self.expanded.clear();
        }
        self.context = context;
        self.dismissed = false;
        self.selected = 0;
        self.rebuild_rows();
    }

    pub fn dismiss(&mut self) {
        self.dismissed = true;
        self.invalidate();
        self.snapshot = None;
        self.rows.clear();
        self.parents.clear();
        self.expanded.clear();
        self.tree = false;
    }

    pub fn reopen_if_dismissed(&mut self) -> bool {
        if self.dismissed && self.context.is_some() {
            self.dismissed = false;
            true
        } else {
            false
        }
    }

    pub fn invalidate(&mut self) {
        self.rendered = None;
    }

    pub fn select_mouse(&mut self, index: usize) -> bool {
        if self.rendered.is_none() || index >= self.rows.len() {
            return false;
        }
        self.selected = index;
        self.invalidate();
        true
    }

    pub fn sync_snapshot(&mut self, snapshot: Option<&Arc<ProjectFileSnapshot>>) {
        if match (&self.snapshot, snapshot) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        } {
            return;
        }
        let mut selected_path = None;
        let mut expanded_paths = BTreeSet::new();
        if let Some(old) = &self.snapshot
            && snapshot.is_some_and(|new| old.generation == new.generation)
        {
            selected_path = self
                .rows
                .get(self.selected)
                .map(|&index| old.entries[index].path.clone());
            expanded_paths.extend(
                self.expanded
                    .iter()
                    .map(|&index| old.entries[index].path.clone()),
            );
        }
        self.snapshot = snapshot.cloned();
        self.expanded.clear();
        self.parents.clear();
        if let Some(snapshot) = &self.snapshot {
            let directories: BTreeMap<_, _> = snapshot
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.kind == ProjectFileKind::Directory)
                .map(|(index, entry)| (entry.path.as_str(), index))
                .collect();
            self.expanded.extend(
                expanded_paths
                    .iter()
                    .filter_map(|path| directories.get(path.as_str()).copied()),
            );
            self.parents = snapshot
                .entries
                .iter()
                .map(|entry| {
                    entry
                        .path
                        .rsplit_once('/')
                        .and_then(|(parent, _)| directories.get(parent).copied())
                })
                .collect();
        }
        self.selected = 0;
        self.rebuild_rows();
        if let (Some(path), Some(snapshot)) = (selected_path, &self.snapshot)
            && let Some(index) = self
                .rows
                .iter()
                .position(|&index| snapshot.entries[index].path == path)
        {
            self.selected = index;
        }
    }

    fn rebuild_rows(&mut self) {
        self.invalidate();
        self.rows.clear();
        let (Some(snapshot), Some(context)) = (&self.snapshot, &self.context) else {
            return;
        };
        if context.overlong {
            return;
        }
        if self.tree {
            self.rows
                .extend((0..snapshot.entries.len()).filter(|&index| {
                    let mut parent = self.parents[index];
                    // The validated snapshot is parent-before-child. Never synthesize
                    // absent directories or imply a truncated directory is empty.
                    while let Some(index) = parent {
                        if !self.expanded.contains(&index) {
                            return false;
                        }
                        parent = self.parents[index];
                    }
                    true
                }));
        } else {
            let sensitive = context.query.chars().any(char::is_uppercase);
            let query = if sensitive {
                context.query.clone()
            } else {
                context.query.to_lowercase()
            };
            let mut ranked: Vec<_> = snapshot
                .entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    score(&entry_path(entry), &query, sensitive).map(|score| (index, score))
                })
                .collect();
            if !context.query.is_empty() {
                ranked.sort_by(|&(a, a_score), &(b, b_score)| {
                    b_score
                        .cmp(&a_score)
                        .then_with(|| {
                            snapshot.entries[a]
                                .path
                                .len()
                                .cmp(&snapshot.entries[b].path.len())
                        })
                        .then_with(|| snapshot.entries[a].path.cmp(&snapshot.entries[b].path))
                });
            }
            self.rows.extend(
                ranked
                    .into_iter()
                    .take(RESULT_LIMIT)
                    .map(|(index, _)| index),
            );
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    pub fn toggle_tree(&mut self) {
        let selected = self.rows.get(self.selected).copied();
        self.tree = !self.tree;
        if self.tree {
            let mut parent = selected.and_then(|index| self.parents[index]);
            while let Some(index) = parent {
                self.expanded.insert(index);
                parent = self.parents[index];
            }
        }
        self.rebuild_rows();
        self.selected = selected
            .and_then(|index| self.rows.iter().position(|row| *row == index))
            .unwrap_or(0);
    }

    pub fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
        self.invalidate();
    }

    pub fn move_down(&mut self) {
        self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1));
        self.invalidate();
    }

    pub fn collapse_or_parent(&mut self) {
        if !self.tree {
            return;
        }
        let Some(index) = self.rows.get(self.selected).copied() else {
            return;
        };
        if self.rendered != Some(index) {
            return;
        }
        if !self.expanded.remove(&index)
            && let Some(parent) = self.parents[index]
        {
            self.selected = self.rows.iter().position(|row| *row == parent).unwrap_or(0);
        }
        self.rebuild_rows();
    }

    pub fn expand(&mut self) {
        if !self.tree {
            return;
        }
        let Some(index) = self.rows.get(self.selected).copied() else {
            return;
        };
        if self.rendered != Some(index) {
            return;
        }
        let snapshot = self.snapshot.as_ref().expect("row has snapshot");
        if snapshot.entries[index].kind == ProjectFileKind::Directory {
            self.expanded.insert(index);
            self.rebuild_rows();
        }
    }

    pub fn confirm(&mut self) -> PickerAction {
        let Some(index) = self.rows.get(self.selected).copied() else {
            return PickerAction::Consumed;
        };
        if self.rendered != Some(index) {
            return PickerAction::Consumed;
        }
        let snapshot = self.snapshot.as_ref().expect("row has snapshot");
        let entry = &snapshot.entries[index];
        if self.tree && entry.kind == ProjectFileKind::Directory {
            if !self.expanded.remove(&index) {
                self.expanded.insert(index);
            }
            self.rebuild_rows();
            PickerAction::Consumed
        } else {
            let reference = format_reference(&entry_path(entry));
            let range = self.context.as_ref().expect("open reference").range.clone();
            PickerAction::Replace(range, reference)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn snapshot(paths: &[(&str, ProjectFileKind)]) -> Arc<ProjectFileSnapshot> {
        Arc::new(ProjectFileSnapshot {
            generation: 1,
            entries: paths
                .iter()
                .map(|(path, kind)| ProjectFileEntry {
                    path: (*path).into(),
                    kind: *kind,
                })
                .collect(),
            truncated: false,
        })
    }

    #[test]
    fn reference_format_matches_shared_python_cases() {
        let cases: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/tui_file_references.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            assert_eq!(
                format_reference(case["path"].as_str().unwrap()),
                case["reference"]
            );
        }
    }

    #[test]
    fn token_detection_preserves_boundaries_quotes_multiline_and_suffixes() {
        for text in [
            "",
            "email@example.com",
            "prefix@file",
            "done @file ",
            "@\"some file\" next",
        ] {
            assert!(reference(text, text.len(), false).is_none(), "{text}");
        }
        for (text, query) in [
            ("@", ""),
            ("Explain @run", "run"),
            ("first line\n@资料", "资料"),
            ("@\"example fi", "example fi"),
            ("@\"a \\\"quote", "a \"quote"),
            ("@\"example file.py\"", "example file.py"),
        ] {
            assert_eq!(
                reference(text, text.len(), false).unwrap().query,
                query,
                "{text}"
            );
        }
        let text = "prefix @runner.rs suffix";
        let cursor = text.len() - "ner.rs suffix".len();
        let token = reference(text, cursor, false).unwrap();
        assert_eq!(token.query, "run");
        assert_eq!(&text[token.range], "@runner.rs");
        assert!(reference(text, text.len() + 1, false).is_none());
        assert!(reference(text, cursor, true).is_none());
    }

    #[test]
    fn fuzzy_matching_is_smart_case_bounded_and_stable() {
        assert!(score("src/FooBar.rs", "FB", true).is_some());
        assert!(score("src/foobar.rs", "FB", true).is_none());
        assert!(score("src/FooBar.rs", "fb", false).is_some());
        assert!(score("src/资料.rs", "资料", false).is_some());
        assert!(score("src/main.rs", "missing", false).is_none());
        let mut picker = FilePicker::default();
        picker.sync_text("@", 1, false);
        let data = Arc::new(ProjectFileSnapshot {
            generation: 1,
            entries: (0..10_000)
                .map(|i| ProjectFileEntry {
                    path: format!("file{i:05}.rs"),
                    kind: ProjectFileKind::File,
                })
                .collect(),
            truncated: true,
        });
        picker.sync_snapshot(Some(&data));
        assert_eq!(picker.rows().len(), RESULT_LIMIT);
        assert_eq!(picker.rows()[0], 0);
        picker.sync_text("@9999", 5, false);
        assert_eq!(picker.rows(), &[9999]);
        let overlong = format!("@{}", "x".repeat(QUERY_BYTES_LIMIT + 1));
        picker.sync_text(&overlong, overlong.len(), false);
        assert!(picker.is_overlong());
        assert!(
            picker.rows().is_empty(),
            "never silently truncate the query"
        );
    }

    #[test]
    fn tree_navigation_and_generation_retention_work_without_rendering() {
        let mut picker = FilePicker::default();
        picker.sync_text("@runner", 7, false);
        let data = snapshot(&[
            ("src", ProjectFileKind::Directory),
            ("src/agent", ProjectFileKind::Directory),
            ("src/agent/runner.rs", ProjectFileKind::File),
            ("tests", ProjectFileKind::Directory),
        ]);
        picker.sync_snapshot(Some(&data));
        assert_eq!(picker.rows(), &[2]);
        assert_eq!(picker.confirm(), PickerAction::Consumed);
        picker.mark_rendered(Some(2));
        assert_eq!(
            picker.confirm(),
            PickerAction::Replace(0..7, "@src/agent/runner.rs".into())
        );

        picker.toggle_tree();
        assert!(picker.is_tree());
        assert_eq!(picker.rows(), &[0, 1, 2, 3]);
        assert_eq!(picker.rows()[picker.selected()], 2);
        picker.mark_rendered(Some(2));
        picker.collapse_or_parent();
        assert_eq!(picker.rows()[picker.selected()], 1);
        picker.mark_rendered(Some(1));
        assert_eq!(picker.confirm(), PickerAction::Consumed);
        assert_eq!(picker.rows(), &[0, 1, 3]);
        picker.toggle_tree();
        assert!(!picker.is_tree());
        assert_eq!(picker.rows(), &[2]);
        assert_eq!(picker.query(), Some("runner"));
    }
}
