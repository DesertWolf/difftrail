// This file is a *module*. main.rs pulls it in with `mod snapshot;`.
// Everything is private to this file unless marked `pub` ("public"), so we mark
// the things main.rs needs to use.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

// An `enum` is "one of these choices". A value of ChangeKind is exactly one
// of Created, Modified or Deleted. `derive` asks Rust to write some boilerplate
// for us: Debug (printing with {:?}), Clone (copying), PartialEq (== and assert_eq!).
// `Serialize` / `Deserialize` come from the `serde` crate: with these two
// derives the compiler writes the code that turns a ChangeKind into text
// (and back) for us. `rename_all` makes the text "created", not "Created",
// which is what ends up in snapshots.jsonl.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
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
    // True if this change was found when a saved session was reopened: the
    // file was edited while difftrail was closed. `time` is then when we
    // noticed it, not when it happened.
    pub offline: bool,
    // `Some(id)` if this snapshot was made by pressing `r` to restore the
    // file to an earlier snapshot (or undelete it): which snapshot it was
    // restored from. `Some(0)` is special: snapshot ids start at 1, so 0
    // can't be a real one; it means "restored to the launch version" (what
    // was on disk when difftrail started), which has no snapshot of its own.
    // `None` means an ordinary change.
    pub restored_from: Option<usize>,
}

// What session mode compares against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineSource {
    // The files as they were on disk when difftrail started.
    Start,
    // The last git commit (HEAD). `head` is its short hash, e.g. "a1b2c3d".
    Git { head: String },
}

pub struct History {
    pub snapshots: Vec<Snapshot>,
    // HashMap: a lookup table from key (file path) to value (its latest text).
    latest: HashMap<PathBuf, String>,

    // Two different starting points, on purpose:
    //
    // `start` is what was ON DISK when difftrail launched. It is where every
    // file's history begins: the first snapshot of a file is diffed against
    // it (step and turn modes), and it decides whether a change is real.
    start: HashMap<PathBuf, String>,
    // `baseline` is what SESSION mode compares against: the HEAD commit in
    // git mode, or a copy of `start` otherwise. The two differ exactly when
    // you had uncommitted work at launch.
    baseline: HashMap<PathBuf, String>,
    baseline_source: BaselineSource,
    // Paths whose `start` and `baseline` differ: things already changed (or
    // untracked, or deleted) before this session began. Worked out once, in
    // `finish_baseline`.
    launch_changes: Vec<PathBuf>,
}

impl History {
    pub fn new() -> Self {
        History {
            snapshots: Vec::new(),
            latest: HashMap::new(),
            start: HashMap::new(),
            baseline: HashMap::new(),
            baseline_source: BaselineSource::Start,
            launch_changes: Vec::new(),
        }
    }

    // Record a file's on-disk contents at launch, WITHOUT making a snapshot.
    // Ownership: `contents: String` (no `&`) means the caller hands the String
    // over to us. We move it into the map; the caller can't use it afterwards.
    pub fn set_start(&mut self, path: PathBuf, contents: String) {
        // Two maps need the text, so one copy is cloned and the original moved.
        self.start.insert(path.clone(), contents.clone());
        self.latest.insert(path, contents);
    }

    // Record a file's contents in the git baseline (HEAD).
    pub fn set_git_baseline(&mut self, path: PathBuf, contents: String) {
        self.baseline.insert(path, contents);
    }

    // Call once everything has been loaded. In `Start` mode the baseline is
    // simply a copy of `start`; in `Git` mode it keeps what was loaded from HEAD.
    pub fn finish_baseline(&mut self, source: BaselineSource) {
        self.launch_changes.clear();
        match &source {
            BaselineSource::Start => self.baseline = self.start.clone(),
            BaselineSource::Git { .. } => {
                // BTreeSet: sorted, no duplicates. Every path known to either
                // side, kept if the two sides disagree. (`Option<&String>`
                // compares fine: None == None, Some(a) == Some(b) if a == b.)
                let mut paths: BTreeSet<&PathBuf> = self.start.keys().collect();
                paths.extend(self.baseline.keys());
                self.launch_changes = paths
                    .into_iter()
                    .filter(|p| self.start.get(*p) != self.baseline.get(*p))
                    .cloned()
                    .collect();
            }
        }
        self.baseline_source = source;
    }

    // The contents of a file at launch (None if it didn't exist on disk).
    pub fn start_of(&self, path: &Path) -> Option<&str> {
        self.start.get(path).map(|s| s.as_str())
    }

    // The contents session mode compares against (None if it didn't exist).
    pub fn baseline_of(&self, path: &Path) -> Option<&str> {
        self.baseline.get(path).map(|s| s.as_str())
    }

    // Files that already differed from the baseline at launch, sorted.
    pub fn launch_changes(&self) -> &[PathBuf] {
        &self.launch_changes
    }

    // For the status bar: "start" or "HEAD a1b2c3d".
    pub fn baseline_label(&self) -> String {
        match &self.baseline_source {
            BaselineSource::Start => "start".to_string(),
            BaselineSource::Git { head } => format!("HEAD {head}"),
        }
    }

    // ---- "as of" helpers, used by the timeline ----
    // `upto_id` is a snapshot id (they start at 1). Id N lives at index N - 1,
    // so the snapshots up to and including id N are the slice `[..N]`.
    // `.min(len)` keeps the slice end inside the Vec: slicing past the end
    // would panic, and `usize` can't go below 0 either, so we clamp instead.
    // Rebuild a History from what was saved on disk (see store.rs). The
    // snapshots are replayed in order to work out the latest contents.
    pub fn from_saved(
        start: HashMap<PathBuf, String>,
        baseline: HashMap<PathBuf, String>,
        source: BaselineSource,
        snapshots: Vec<Snapshot>,
    ) -> Self {
        let mut history = History::new();
        history.latest = start.clone();
        history.start = start;
        // `finish_baseline` copies `start` for the start baseline and works
        // out the launch changes for git, so it needs `baseline` filled in first.
        history.baseline = baseline;
        history.finish_baseline(source);
        for snap in &snapshots {
            match &snap.contents {
                Some(text) => history.latest.insert(snap.path.clone(), text.clone()),
                None => history.latest.remove(&snap.path),
            };
        }
        history.snapshots = snapshots;
        history
    }

    // Every file as it is now (as of the newest snapshot), for saving.
    pub fn latest_files(&self) -> impl Iterator<Item = (&PathBuf, &String)> {
        self.latest.iter()
    }

    fn upto(&self, upto_id: usize) -> &[Snapshot] {
        &self.snapshots[..upto_id.min(self.snapshots.len())]
    }

    // Paths with at least one snapshot whose id is <= upto_id, most recently
    // changed first.
    pub fn files_at(&self, upto_id: usize) -> Vec<&Path> {
        let mut seen: HashSet<&Path> = HashSet::new();
        let mut out = Vec::new();
        // `.rev()` walks newest-first, so the first time we meet a path is
        // its newest snapshot; `insert` returns true only that first time.
        for snap in self.upto(upto_id).iter().rev() {
            if seen.insert(snap.path.as_path()) {
                out.push(snap.path.as_path());
            }
        }
        out
    }

    // The newest snapshot of `path` with id <= upto_id.
    pub fn latest_for(&self, path: &Path, upto_id: usize) -> Option<&Snapshot> {
        self.upto(upto_id).iter().rev().find(|s| s.path == path)
    }

    // The file's contents as of snapshot `id`: the newest snapshot of the path
    // at or before `id`, or what was on disk at launch if it hasn't changed yet.
    // `None` means the file did not exist at that point (new, or deleted).
    pub fn contents_at(&self, path: &Path, id: usize) -> Option<&str> {
        match self.latest_for(path, id) {
            Some(snap) => snap.contents.as_deref(),
            None => self.start_of(path),
        }
    }

    // Look up a snapshot by id. Ids start at 1, so id N is at index N - 1.
    pub fn get(&self, id: usize) -> Option<&Snapshot> {
        self.snapshots.get(id.checked_sub(1)?)
    }

    // What `r` (restore) would put back for `path`, as of snapshot `upto_id`:
    // its text and which snapshot it came from. Walks backward from `upto_id`
    // for the newest snapshot of this path that still has contents, so a
    // deleted file finds its last version before the delete (an "undelete").
    // If no snapshot of this path has ever had contents (it was there when
    // difftrail started and the very first thing that happened to it was a
    // delete, with no edit recorded in between), fall back to what was on
    // disk at launch (`start_of`), using id 0 to mean "the launch version"
    // (see the comment on `Snapshot::restored_from`). `None` means there is
    // truly nothing to restore: the file never existed, before or after.
    pub fn restore_candidate(&self, path: &Path, upto_id: usize) -> Option<(&str, usize)> {
        let from_snapshot = self
            .upto(upto_id)
            .iter()
            .rev()
            .find(|s| s.path == path && s.contents.is_some())
            .map(|s| (s.contents.as_deref().unwrap(), s.id));
        from_snapshot.or_else(|| self.start_of(path).map(|text| (text, 0)))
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
            None => self.start_of(&current.path),
        }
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
        self.record_as(path, contents, false, None)
    }

    // Like `record`, for a change found while difftrail was closed.
    pub fn record_offline(&mut self, path: &Path, contents: Option<String>) -> Option<&Snapshot> {
        self.record_as(path, contents, true, None)
    }

    // Like `record`, for a file put back by `r` (restore). `from_id` is the
    // snapshot it was restored from (0 for the launch version, see
    // `restore_candidate` and `Snapshot::restored_from`), remembered on the
    // new snapshot so the diff header and timeline can say where it came
    // from. Dedupes just like `record`: if the file already has these
    // contents, nothing is added (so the watcher noticing the same write
    // afterwards never makes a second snapshot for one restore).
    pub fn record_restore(
        &mut self,
        path: &Path,
        contents: Option<String>,
        from_id: usize,
    ) -> Option<&Snapshot> {
        self.record_as(path, contents, false, Some(from_id))
    }

    fn record_as(
        &mut self,
        path: &Path,
        contents: Option<String>,
        offline: bool,
        restored_from: Option<usize>,
    ) -> Option<&Snapshot> {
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
            offline,
            restored_from,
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
        h.set_start(p("a.txt"), "one".into());
        h.finish_baseline(BaselineSource::Start);
        assert!(h.record(&p("a.txt"), Some("one".into())).is_none());
        let snap = h.record(&p("a.txt"), Some("two".into())).unwrap();
        assert_eq!(snap.kind, ChangeKind::Modified);
    }

    #[test]
    fn before_walks_back_through_edits() {
        let mut h = History::new();
        h.set_start(p("a.txt"), "base".into());
        h.finish_baseline(BaselineSource::Start);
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

    fn history_of_six() -> History {
        let mut h = History::new();
        h.record(&p("a.txt"), Some("1".into())); // 1
        h.record(&p("b.txt"), Some("1".into())); // 2
        h.record(&p("a.txt"), Some("2".into())); // 3
        h.record(&p("c.txt"), Some("1".into())); // 4
        h.record(&p("b.txt"), None); // 5
        h.record(&p("a.txt"), Some("3".into())); // 6
        h
    }

    #[test]
    fn files_at_lists_recent_first_up_to_id() {
        let h = history_of_six();
        assert_eq!(h.files_at(3), [p("a.txt"), p("b.txt")]);
        assert_eq!(h.files_at(4), [p("c.txt"), p("a.txt"), p("b.txt")]);
        assert_eq!(h.files_at(6), [p("a.txt"), p("b.txt"), p("c.txt")]);
        assert!(h.files_at(0).is_empty());
        assert_eq!(h.files_at(999).len(), 3); // past the end is clamped
    }

    #[test]
    fn latest_for_respects_the_playhead() {
        let h = history_of_six();
        assert_eq!(h.latest_for(&p("a.txt"), 2).unwrap().id, 1);
        assert_eq!(h.latest_for(&p("a.txt"), 5).unwrap().id, 3);
        assert_eq!(h.latest_for(&p("a.txt"), 6).unwrap().id, 6);
        assert!(h.latest_for(&p("c.txt"), 3).is_none()); // not created yet
        assert_eq!(
            h.latest_for(&p("b.txt"), 5).unwrap().kind,
            ChangeKind::Deleted
        );
    }

    #[test]
    fn contents_at_walks_baseline_edits_and_delete() {
        let mut h = History::new();
        h.set_start(p("a.txt"), "base".into());
        h.finish_baseline(BaselineSource::Start);
        h.record(&p("a.txt"), Some("v1".into())); // 1
        h.record(&p("b.txt"), Some("new".into())); // 2
        h.record(&p("a.txt"), None); // 3: deleted
        h.record(&p("a.txt"), Some("v2".into())); // 4: back again
        assert_eq!(h.contents_at(&p("a.txt"), 0), Some("base")); // before anything
        assert_eq!(h.contents_at(&p("a.txt"), 1), Some("v1"));
        assert_eq!(h.contents_at(&p("a.txt"), 2), Some("v1"));
        assert_eq!(h.contents_at(&p("a.txt"), 3), None); // deleted by then
        assert_eq!(h.contents_at(&p("a.txt"), 4), Some("v2"));
        assert_eq!(h.contents_at(&p("b.txt"), 1), None); // not created yet
        assert_eq!(h.contents_at(&p("b.txt"), 2), Some("new"));
        assert_eq!(h.contents_at(&p("nope"), 4), None);
    }

    #[test]
    fn start_mode_baseline_is_a_copy_of_start() {
        let mut h = History::new();
        h.set_start(p("a.txt"), "disk".into());
        h.finish_baseline(BaselineSource::Start);
        assert_eq!(h.baseline_of(&p("a.txt")), Some("disk"));
        assert_eq!(h.start_of(&p("a.txt")), Some("disk"));
        assert!(h.launch_changes().is_empty());
        assert_eq!(h.baseline_label(), "start");
    }

    #[test]
    fn git_baseline_and_start_are_kept_apart() {
        let mut h = History::new();
        // On disk at launch:        a edited, b deleted, c untracked, d same.
        h.set_start(p("a.txt"), "edited".into());
        h.set_start(p("c.txt"), "untracked".into());
        h.set_start(p("d.txt"), "same".into());
        // In HEAD:
        h.set_git_baseline(p("a.txt"), "committed".into());
        h.set_git_baseline(p("b.txt"), "was here".into());
        h.set_git_baseline(p("d.txt"), "same".into());
        h.finish_baseline(BaselineSource::Git {
            head: "a1b2c3d".into(),
        });

        assert_eq!(h.baseline_label(), "HEAD a1b2c3d");
        assert_eq!(h.launch_changes(), [p("a.txt"), p("b.txt"), p("c.txt")]);
        // Session mode compares with HEAD...
        assert_eq!(h.baseline_of(&p("a.txt")), Some("committed"));
        assert_eq!(h.baseline_of(&p("c.txt")), None);
        // ...while history starts from the disk: the first edit of a.txt is
        // diffed against "edited", and a file's contents "as of" nothing yet
        // is what was on disk.
        assert_eq!(h.start_of(&p("a.txt")), Some("edited"));
        assert_eq!(h.start_of(&p("b.txt")), None);
        h.record(&p("a.txt"), Some("edited more".into()));
        assert_eq!(h.before(1), Some("edited"));
        assert_eq!(h.contents_at(&p("a.txt"), 0), Some("edited"));
        assert_eq!(h.contents_at(&p("b.txt"), 1), None); // deleted from disk
        // Same as on disk at launch: not a change.
        assert!(h.record(&p("d.txt"), Some("same".into())).is_none());
    }

    #[test]
    fn finishing_again_replaces_a_partly_loaded_git_baseline() {
        let mut h = History::new();
        h.set_start(p("a.txt"), "disk".into());
        h.set_git_baseline(p("a.txt"), "half loaded".into());
        // Loading git failed part way: fall back to the start baseline.
        h.finish_baseline(BaselineSource::Start);
        assert_eq!(h.baseline_of(&p("a.txt")), Some("disk"));
        assert!(h.launch_changes().is_empty());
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

    // ---- restore (`r`) ----

    #[test]
    fn restore_candidate_finds_the_newest_version_with_contents() {
        let mut h = History::new();
        h.record(&p("a.txt"), Some("one".into())); // 1
        h.record(&p("a.txt"), Some("two".into())); // 2
        h.record(&p("a.txt"), None); // 3: deleted
        assert_eq!(h.restore_candidate(&p("a.txt"), 2), Some(("two", 2)));
        // Deleted by #3: offers the undelete (what was there just before).
        assert_eq!(h.restore_candidate(&p("a.txt"), 3), Some(("two", 2)));
        // Before it ever existed: nothing to offer.
        assert_eq!(h.restore_candidate(&p("a.txt"), 0), None);
        // Never touched at all: nothing to offer.
        assert_eq!(h.restore_candidate(&p("ghost.txt"), 3), None);
    }

    #[test]
    fn restore_candidate_falls_back_to_the_launch_version() {
        let mut h = History::new();
        h.set_start(p("a.txt"), "launch".into());
        h.finish_baseline(BaselineSource::Start);
        // Deleted right away: no snapshot of this path ever had contents.
        h.record(&p("a.txt"), None); // 1
        assert_eq!(h.restore_candidate(&p("a.txt"), 1), Some(("launch", 0)));
        // A file that never existed at all, even at launch: still nothing.
        assert_eq!(h.restore_candidate(&p("ghost.txt"), 1), None);
    }

    #[test]
    fn record_restore_sets_restored_from_and_dedupes_like_record() {
        let mut h = History::new();
        h.record(&p("a.txt"), Some("one".into())); // 1
        h.record(&p("a.txt"), Some("two".into())); // 2
        let snap = h
            .record_restore(&p("a.txt"), Some("one".into()), 1)
            .unwrap();
        assert_eq!(snap.id, 3);
        assert_eq!(snap.restored_from, Some(1));
        assert_eq!(snap.kind, ChangeKind::Modified);
        // The same contents again, restored or not: no new snapshot.
        assert!(
            h.record_restore(&p("a.txt"), Some("one".into()), 1)
                .is_none()
        );
        assert!(h.record(&p("a.txt"), Some("one".into())).is_none());
        assert_eq!(h.snapshots.len(), 3);
    }

    #[test]
    fn record_restore_accepts_from_id_zero_for_the_launch_version() {
        let mut h = History::new();
        h.set_start(p("a.txt"), "launch".into());
        h.finish_baseline(BaselineSource::Start);
        h.record(&p("a.txt"), None); // 1: deleted, no snapshot ever had contents
        let snap = h
            .record_restore(&p("a.txt"), Some("launch".into()), 0)
            .unwrap();
        assert_eq!(snap.restored_from, Some(0));
        assert_eq!(snap.kind, ChangeKind::Created);
    }
}
