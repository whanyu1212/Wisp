#![cfg(unix)]

use std::collections::HashSet;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use wisp_search::project_walk::{ProjectWalk, ProjectWalkStep};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempTree(PathBuf);

impl TempTree {
    fn new(name: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wisp-project-walk-{}-{}-{id}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn walks_sorted_directories_skips_ignored_symlinks_and_unsafe_names() {
    let tree = TempTree::new("basic");
    let root = tree.path();
    fs::create_dir_all(root.join(".git/objects")).unwrap();
    fs::create_dir_all(root.join("Build/out")).unwrap();
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::write(root.join(".hidden"), "").unwrap();
    fs::write(root.join("src/a.py"), "").unwrap();
    fs::write(root.join("src/nested/b.py"), "").unwrap();
    fs::write(root.join("bad\nname"), "").unwrap();
    fs::write(root.join("back\\slash"), "").unwrap();
    symlink(root.join("src"), root.join("src_link")).unwrap();

    let dir = File::open(root).unwrap();
    let ignored: HashSet<String> = [".git", "build"].into_iter().map(str::to_owned).collect();
    let mut walk = ProjectWalk::new(dir.as_raw_fd(), ignored).unwrap();

    let mut visited = Vec::new();
    while walk.has_pending() {
        let Some(step) = walk.next_directory(1_000).unwrap() else {
            break;
        };
        let ProjectWalkStep::Directory {
            relative,
            depth,
            entries,
            ..
        } = step
        else {
            panic!("unexpected budget exhaustion");
        };
        let children: Vec<(String, u64, u64)> = entries
            .iter()
            .filter(|entry| entry.is_dir)
            .map(|entry| (entry.name.clone(), entry.device, entry.inode))
            .collect();
        let names: Vec<String> = entries.into_iter().map(|e| e.name).collect();
        visited.push((relative, depth, names));
        walk.descend(children);
    }

    assert_eq!(
        visited,
        vec![
            (
                String::new(),
                0,
                vec![".hidden".to_owned(), "src".to_owned()]
            ),
            (
                "src".to_owned(),
                1,
                vec!["a.py".to_owned(), "nested".to_owned()]
            ),
            ("src/nested".to_owned(), 2, vec!["b.py".to_owned()]),
        ]
    );
}

#[test]
fn omits_directory_at_exact_examination_budget_boundary() {
    let tree = TempTree::new("budget");
    let root = tree.path();
    for i in 0..5 {
        fs::write(root.join(format!("f{i}.txt")), "").unwrap();
    }

    let dir = File::open(root).unwrap();
    let mut exact = ProjectWalk::new(dir.as_raw_fd(), HashSet::new()).unwrap();
    assert_eq!(
        exact.next_directory(5).unwrap(),
        Some(ProjectWalkStep::BudgetExhausted)
    );

    let mut generous = ProjectWalk::new(dir.as_raw_fd(), HashSet::new()).unwrap();
    match generous.next_directory(6).unwrap() {
        Some(ProjectWalkStep::Directory {
            examined, entries, ..
        }) => {
            assert_eq!(examined, 5);
            assert_eq!(entries.len(), 5);
        }
        other => panic!("expected directory, got {other:?}"),
    }
}

#[test]
fn skips_swapped_subdirectory_symlink_without_descending() {
    let tree = TempTree::new("swap");
    let root = tree.path().join("root");
    let outside = tree.path().join("outside");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/inside.txt"), "").unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "").unwrap();

    let dir = File::open(&root).unwrap();
    let mut walk = ProjectWalk::new(dir.as_raw_fd(), HashSet::new()).unwrap();
    let Some(ProjectWalkStep::Directory { entries, .. }) = walk.next_directory(100).unwrap() else {
        panic!("expected root directory");
    };
    let sub = &entries[0];
    assert_eq!(sub.name, "sub");
    walk.descend(vec![(sub.name.clone(), sub.device, sub.inode)]);

    fs::rename(root.join("sub"), tree.path().join("moved")).unwrap();
    symlink(&outside, root.join("sub")).unwrap();

    assert_eq!(walk.next_directory(100).unwrap(), None);
}
