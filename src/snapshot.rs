// This file is a *module*. main.rs pulls it in with `mod snapshot;`.
// Everything is private to this file unless marked `pub` ("public"), so we mark
// the things main.rs needs to use.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};

// An `enum` is "one of these choices". A value of ChangeKind is exactly one
// of Created, Modified or Deleted. `derive` asks Rust to write some boilerplate
// for us: Debug (printing with {:?}), Clone (copying), PartialEq (== and assert_eq!).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
}

impl ChangeKind {
    // `&self` borrows the value read-only. `&'static str` is a piece of text
    // baked into the program, so it lives for the whole run.
    pub fn label(&self) -> &'static str {
        match self {
            ChangeKind::Created => "created",
            ChangeKind::Modified => "modified",
            ChangeKind::Deleted => "deleted",
        }
    }
}

// A `struct` is "all of these fields together" (an enum is "one of", a struct
// is "all of"). One Snapshot describes one real change.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: usize,
    pub path: PathBuf, // relative to the watched folder
    pub kind: ChangeKind,
    // `Option<String>` is either `Some(text)` or `None`. Rust has no null;
    // Option makes "might be missing" explicit. None means the file was deleted.
    pub contents: Option<String>,
    pub time: DateTime<Local>,
}

pub struct History {
    pub snapshots: Vec<Snapshot>,
    // HashMap: a lookup table from key (file path) to value (its latest text).
    latest: HashMap<PathBuf, String>,
    // The contents each file had at startup, kept so we can diff the first edit.
    baseline: HashMap<PathBuf, String>,
}

impl History {
    pub fn new() -> Self {
        History {
            snapshots: Vec::new(),
            latest: HashMap::new(),
            baseline: HashMap::new(),
        }
    }

    // Load a file's contents as the starting point WITHOUT making a snapshot.
    // Ownership: `contents: String` (no `&`) means the caller hands the String
    // over to us. We move it into the map; the caller can't use it afterwards.
    pub fn set_baseline(&mut self, path: PathBuf, contents: String) {
        // Two maps need the text, so one copy is cloned and the original moved.
        self.baseline.insert(path.clone(), contents.clone());
        self.latest.insert(path, contents);
    }

    // The contents of a file at startup / right now (None if it didn't / doesn't exist).
    pub fn baseline_of(&self, path: &Path) -> Option<&str> {
        self.baseline.get(path).map(|s| s.as_str())
    }

    pub fn current_of(&self, path: &Path) -> Option<&str> {
        self.latest.get(path).map(|s| s.as_str())
    }

    // Look up a snapshot by id. Ids start at 1, so id N is at index N - 1.
    pub fn get(&self, id: usize) -> Option<&Snapshot> {
        self.snapshots.get(id.checked_sub(1)?)
    }

    // The contents of this snapshot's file just before the snapshot, or None
    // if the file did not exist then.
    //
    // Why `&str` and not `String`? Returning a String would copy the whole file.
    // `&str` is a borrow: a window onto text that History already owns. The
    // signature `(&self) -> Option<&str>` has a hidden rule (a "lifetime"): the
    // returned text lives only as long as the borrow of `self`, so you can't
    // keep it after History changes. The compiler fills this in for us.
    pub fn before(&self, id: usize) -> Option<&str> {
        let index = id.checked_sub(1)?;
        let current = self.snapshots.get(index)?;
        // `[..index]` = all snapshots earlier than this one. `.iter().rev()`
        // walks them newest-first. `find` takes a closure (a tiny inline
        // function, `|s| ...`) and returns the first snapshot where it is true.
        let earlier = self.snapshots[..index]
            .iter()
            .rev()
            .find(|s| s.path == current.path);
        match earlier {
            // `as_deref` turns `&Option<String>` into `Option<&str>`.
            // (A Deleted snapshot has None, meaning "didn't exist".)
            Some(snap) => snap.contents.as_deref(),
            None => self.baseline.get(&current.path).map(|s| s.as_str()),
        }
    }

    // How many files we are currently tracking.
    pub fn tracked_files(&self) -> usize {
        self.latest.len()
    }

    // How many distinct files have at least one snapshot.
    pub fn files_with_snapshots(&self) -> usize {
        let mut paths: Vec<&PathBuf> = self.snapshots.iter().map(|s| &s.path).collect();
        paths.sort();
        paths.dedup();
        paths.len()
    }

    // `&mut self` means "borrow me so I can be changed". Only one `&mut`
    // borrow can exist at a time, which is how Rust avoids data races.
    // `contents` is `Some(text)` if the file exists now, `None` if it is gone.
    // Returns `Some(&Snapshot)` if something really changed, else `None`.
    pub fn record(&mut self, path: &Path, contents: Option<String>) -> Option<&Snapshot> {
        let kind = match (&contents, self.latest.get(path)) {
            // File exists and matches what we already have: no change.
            (Some(new), Some(old)) if new == old => return None,
            (Some(_), Some(_)) => ChangeKind::Modified,
            (Some(_), None) => ChangeKind::Created,
            (None, Some(_)) => ChangeKind::Deleted,
            // Missing and we never knew about it: nothing to record.
            (None, None) => return None,
        };

        // Update `latest`. We clone (copy) the text because History needs two
        // owners of it: the snapshot and the `latest` map.
        match &contents {
            Some(text) => {
                self.latest.insert(path.to_path_buf(), text.clone());
            }
            None => {
                self.latest.remove(path);
            }
        }

        self.snapshots.push(Snapshot {
            id: self.snapshots.len() + 1,
            path: path.to_path_buf(),
            kind,
            contents, // moved into the snapshot; we're done with it here
            time: Local::now(),
        });
        // `last()` gives `Option<&Snapshot>` - a borrow of the one we just pushed.
        self.snapshots.last()
    }
}

// Tests only compile when you run `cargo test`.
#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn new_file_is_created() {
        let mut h = History::new();
        let snap = h.record(&p("a.txt"), Some("hi\n".into())).unwrap();
        assert_eq!(snap.kind, ChangeKind::Created);
        assert_eq!(snap.id, 1);
        assert_eq!(snap.contents.as_deref(), Some("hi\n"));
    }

    #[test]
    fn same_contents_twice_is_ignored() {
        let mut h = History::new();
        assert!(h.record(&p("a.txt"), Some("hi".into())).is_some());
        assert!(h.record(&p("a.txt"), Some("hi".into())).is_none());
        assert_eq!(h.snapshots.len(), 1);
    }

    #[test]
    fn changed_contents_is_modified() {
        let mut h = History::new();
        h.record(&p("a.txt"), Some("one".into()));
        let snap = h.record(&p("a.txt"), Some("two".into())).unwrap();
        assert_eq!(snap.kind, ChangeKind::Modified);
        assert_eq!(snap.id, 2);
    }

    #[test]
    fn baseline_then_same_is_ignored_but_different_is_modified() {
        let mut h = History::new();
        h.set_baseline(p("a.txt"), "one".into());
        assert!(h.record(&p("a.txt"), Some("one".into())).is_none());
        let snap = h.record(&p("a.txt"), Some("two".into())).unwrap();
        assert_eq!(snap.kind, ChangeKind::Modified);
    }

    #[test]
    fn before_walks_back_through_edits() {
        let mut h = History::new();
        h.set_baseline(p("a.txt"), "base".into());
        h.record(&p("a.txt"), Some("edit1".into())); // id 1
        h.record(&p("b.txt"), Some("other".into())); // id 2
        h.record(&p("a.txt"), Some("edit2".into())); // id 3
        assert_eq!(h.before(1), Some("base"));
        assert_eq!(h.before(2), None); // brand new file
        assert_eq!(h.before(3), Some("edit1"));
        assert_eq!(h.before(99), None);
    }

    #[test]
    fn before_after_delete_is_none() {
        let mut h = History::new();
        h.record(&p("a.txt"), Some("x".into())); // 1
        h.record(&p("a.txt"), None); // 2
        h.record(&p("a.txt"), Some("y".into())); // 3
        assert_eq!(h.before(2), Some("x"));
        assert_eq!(h.before(3), None);
    }

    #[test]
    fn deleted_known_file() {
        let mut h = History::new();
        h.record(&p("a.txt"), Some("hi".into()));
        let snap = h.record(&p("a.txt"), None).unwrap();
        assert_eq!(snap.kind, ChangeKind::Deleted);
        assert_eq!(snap.contents, None);
        // Deleting again does nothing, and re-creating counts as Created.
        assert!(h.record(&p("a.txt"), None).is_none());
        let again = h.record(&p("a.txt"), Some("hi".into())).unwrap();
        assert_eq!(again.kind, ChangeKind::Created);
    }

    #[test]
    fn deleted_unknown_file_is_ignored() {
        let mut h = History::new();
        assert!(h.record(&p("ghost.txt"), None).is_none());
        assert!(h.snapshots.is_empty());
    }
}
