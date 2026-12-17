// All the program's screen state lives in `App`. The UI code (ui.rs) only
// reads it; key presses and new snapshots are the only things that change it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::diff::{FileDiff, diff_text};
use crate::plural;
use crate::restore::{self, OnDisk, PlannedFile};
use crate::review::{Mark, MarkEvent, MarkKind, Reviews};
use crate::risk::{self, Risk};
use crate::snapshot::{ChangeKind, History, Snapshot};
use crate::store::SavedInfo;
use crate::turns::{self, DEFAULT_GAP, Turn};
use crate::watcher::WatchMsg;

// One row of the file list (path and +/- totals).
pub use crate::turns::FileTotals as FileEntry;

// How far Shift+arrow / H / L jump along the timeline.
const JUMP: usize = 10;
// How long a notice stays in the status bar.
const NOTICE_TTL: Duration = Duration::from_secs(5);

// What the diff pane compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareMode {
    // This snapshot against the one before it (what just changed).
    Step,
    // Each file as it was before the playhead's turn started, against its
    // contents as of the playhead: "what did the AI do in this step?"
    Turn,
    // The file as of the playhead against its baseline (everything this
    // session changed).
    Session,
}

pub struct App {
    pub history: History,
    // Where we are in time: an index into `history.snapshots` (0 = oldest).
    // `usize` is an unsigned number, so it can never be negative. That's why
    // moving back uses `saturating_sub` (stops at 0 instead of wrapping
    // around or panicking) and moving forward uses `.min(last)`.
    pub playhead: usize,
    pub selected: usize, // row in the file list (0 = changed most recently)
    pub scroll: u16,     // how many diff lines are scrolled off the top
    pub should_quit: bool,
    pub root: PathBuf,
    // Live mode: the playhead follows every new snapshot.
    pub live: bool,
    pub mode: CompareMode,
    // A pause of at least this long between snapshots starts a new turn.
    pub turn_gap: Duration,
    // Remembers whether the "editing" indicator was showing, so `tick` can
    // tell when it changes and ask for a redraw.
    was_editing: bool,
    pub show_help: bool,
    // On narrow terminals the file list is hidden; Tab shows it on top of the diff.
    pub show_files: bool,
    // Baseline loading progress, for the empty diff pane.
    pub baseline_done: bool,
    pub baseline_files: usize, // files loaded from disk so far
    pub head_files: usize,     // files loaded from the git baseline so far
    // The latest message for the status bar and when it appeared; it fades
    // after NOTICE_TTL. Nothing may print while the UI is up, so every message
    // (errors, skipped files) comes through here.
    pub notice: Option<Notice>,
    // Where history is saved and how big it is; None with `--no-save`.
    pub saved: Option<SavedInfo>,
    // Which file versions you have marked as reviewed (see review.rs).
    pub reviews: Reviews,
    // Marks changed since main.rs last asked, waiting to be saved.
    mark_events: Vec<MarkEvent>,
    // `r` was pressed: waiting for `y` (confirm) or anything else (cancel).
    pub pending_restore: Option<PendingRestore>,
    // `R` was pressed: the same wait, but for rewinding every file.
    pub pending_rewind: Option<PendingRewind>,
}

pub struct Notice {
    pub text: String,
    pub is_error: bool, // errors are shown in red, other notices dim
    pub since: Instant,
}

// What `r` is offering to do, shown in the confirmation popup until the user
// answers (see `start_restore` and `apply_restore`).
pub struct PendingRestore {
    pub path: PathBuf,
    // The snapshot the text below came from (for "restore to #12" and, once
    // written, the new snapshot's `restored_from`). 0 means the file's
    // launch version, which has no snapshot of its own (see
    // `History::restore_candidate`).
    pub from_id: usize,
    pub target: String,
    // What this would do, already worked out: "+5 -12 lines", "re-create
    // deleted file", or "overwrite" (the current file couldn't be read to
    // compare, e.g. it's binary).
    pub what: String,
}

// What `R` is offering to do: the whole plan (see `restore::plan_rewind`),
// shown in the confirmation popup until the user answers.
pub struct PendingRewind {
    // The snapshot id at the playhead: what every file goes back to, and the
    // `restored_from` of every snapshot the rewind makes.
    pub playhead_id: usize,
    pub files: Vec<PlannedFile>,
}

// "#12", or "the launch version" for the special id 0 (see `PendingRestore`).
fn version_label(from_id: usize) -> String {
    if from_id == 0 {
        "the launch version".to_string()
    } else {
        format!("#{from_id}")
    }
}

// What the right-hand pane shows.
pub struct CurrentDiff {
    pub path: PathBuf,
    // The snapshot shown, or None for a pre-existing change that has no
    // snapshot (it was already different from the baseline at launch).
    pub id: Option<usize>,
    // The snapshot was found when a saved session was reopened.
    pub offline: bool,
    pub kind: ChangeKind,
    pub mode: CompareMode,
    // (this turn's number, how many turns), both counting from 1.
    pub turn: Option<(usize, usize)>,
    pub diff: FileDiff,
    // Risky things in this diff, shown above it (see risk.rs).
    pub risks: Vec<Risk>,
    // `Some(id)` if this snapshot was made by `r` (restore): which snapshot
    // it was restored from.
    pub restored_from: Option<usize>,
}

impl App {
    pub fn new(root: PathBuf, history: History) -> Self {
        // Start at the newest snapshot (index 0 if there are none yet).
        let playhead = history.snapshots.len().saturating_sub(1);
        App {
            history,
            playhead,
            selected: 0,
            scroll: 0,
            should_quit: false,
            root,
            live: true,
            mode: CompareMode::Step,
            turn_gap: DEFAULT_GAP,
            was_editing: false,
            show_help: false,
            show_files: false,
            baseline_done: true,
            baseline_files: 0,
            head_files: 0,
            notice: None,
            saved: None,
            reviews: Reviews::default(),
            mark_events: Vec::new(),
            pending_restore: None,
            pending_rewind: None,
        }
    }

    // Builder-style setter: `App::loading(root).with_turn_gap(gap)`.
    pub fn with_turn_gap(mut self, gap: Duration) -> Self {
        self.turn_gap = gap;
        self
    }

    pub fn with_saved(mut self, saved: Option<SavedInfo>) -> Self {
        self.saved = saved;
        self
    }

    pub fn with_reviews(mut self, reviews: Reviews) -> Self {
        self.reviews = reviews;
        self
    }

    // Messages about startup (a resumed session, HEAD moved, ...) shown
    // together in the status bar for a few seconds.
    pub fn with_notes(mut self, notes: &[String]) -> Self {
        if !notes.is_empty() {
            self.set_notice(notes.join(" · "), false);
        }
        self
    }

    // An App for a fresh run: empty history, baseline still loading.
    pub fn loading(root: PathBuf) -> Self {
        let mut app = App::new(root, History::new());
        app.baseline_done = false;
        app
    }

    // Apply one message from the worker thread. Returns true if the screen
    // needs redrawing. Only the main thread calls this, so History never
    // needs a lock.
    pub fn apply(&mut self, msg: WatchMsg) -> bool {
        match msg {
            WatchMsg::StartFile(path, text) => {
                self.history.set_start(path, text);
                self.baseline_files += 1;
                true
            }
            WatchMsg::BaselineFile(path, text) => {
                self.history.set_git_baseline(path, text);
                self.head_files += 1;
                true
            }
            WatchMsg::BaselineDone {
                files,
                source,
                note,
            } => {
                self.history.finish_baseline(source);
                self.baseline_done = true;
                self.baseline_files = files;
                if let Some(note) = note {
                    self.add_to_notice(note);
                }
                true
            }
            WatchMsg::OfflineChanged(path, contents) => {
                let recorded = self.history.record_offline(&path, contents).is_some();
                if recorded && self.live {
                    self.follow_newest();
                }
                recorded
            }
            WatchMsg::CaughtUp { changed: n } => {
                let text = if n == 0 {
                    format!(
                        "resumed: {}, no changes while closed",
                        plural::count(self.history.snapshots.len(), "snapshot")
                    )
                } else {
                    format!("resumed: {} while closed", plural::count(n, "change"))
                };
                self.add_to_notice(text);
                true
            }
            WatchMsg::Changed(path, contents) => {
                // `record` returns None when nothing really changed.
                let recorded = self.history.record(&path, contents).is_some();
                if recorded && self.live {
                    self.follow_newest();
                }
                recorded
            }
            WatchMsg::Skipped(path) => {
                self.set_notice(format!("skipped binary/large: {}", path.display()), false);
                true
            }
            WatchMsg::Error(text) => {
                self.set_notice(text, true);
                true
            }
        }
    }

    fn set_notice(&mut self, text: String, is_error: bool) {
        self.notice = Some(Notice {
            text,
            is_error,
            since: Instant::now(),
        });
    }

    // Add to the current notice if it is still showing, so several startup
    // messages can be read together instead of replacing each other.
    fn add_to_notice(&mut self, text: String) {
        let text = match &self.notice {
            Some(n) if !n.is_error && n.since.elapsed() < NOTICE_TTL => {
                format!("{} · {text}", n.text)
            }
            _ => text,
        };
        self.set_notice(text, false);
    }

    // Call once per loop pass. Clears an expired notice; true if it did.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if matches!(&self.notice, Some(n) if n.since.elapsed() >= NOTICE_TTL) {
            self.notice = None;
            changed = true;
        }
        // The "… editing" label disappears by itself once the gap has passed,
        // with no new snapshot to trigger a redraw, so we watch for it here.
        let editing = self.is_editing();
        if editing != self.was_editing {
            self.was_editing = editing;
            changed = true;
        }
        changed
    }

    // Live, and the newest snapshot is younger than the turn gap: the current
    // turn is probably still in progress.
    pub fn is_editing(&self) -> bool {
        if !self.live {
            return false;
        }
        match self.history.snapshots.last().filter(|s| !s.offline) {
            // `to_std` fails if the clock went backwards: then, not editing.
            Some(last) => (chrono::Local::now() - last.time)
                .to_std()
                .map(|age| age < self.turn_gap)
                .unwrap_or(false),
            None => false,
        }
    }

    // ---- turns ----

    // All turns, recomputed on demand (it's one pass over the snapshots).
    pub fn turns(&self) -> Vec<Turn> {
        turns::group_turns(&self.history.snapshots, self.turn_gap)
    }

    // The turn the playhead is in. `Turn` is a small `Copy` struct, so we
    // return it by value rather than a reference into a temporary Vec.
    pub fn playhead_turn(&self) -> Option<Turn> {
        let all = self.turns();
        turns::turn_of(&all, self.playhead).copied()
    }

    // The playhead's turn number (from 1) and how many turns there are.
    pub fn turn_position(&self) -> Option<(usize, usize)> {
        let all = self.turns();
        let turn = turns::turn_of(&all, self.playhead)?;
        Some((turn.index + 1, all.len()))
    }

    // Files, +/- totals for the playhead's turn so far.
    pub fn turn_summary(&self) -> Option<turns::TurnSummary> {
        let turn = self.playhead_turn()?;
        Some(turns::summarize(&self.history, &turn, self.playhead))
    }

    // The paths in the file list, in order, without computing any diffs.
    fn listed_paths(&self) -> Vec<&Path> {
        match self.mode {
            CompareMode::Turn => match self.playhead_turn() {
                Some(turn) => turns::files_touched(&self.history, &turn, self.playhead),
                None => Vec::new(),
            },
            CompareMode::Step => self.snapshot_paths(),
            // Session mode also lists what was already different from the
            // baseline at launch, even if nothing changed since then.
            CompareMode::Session => {
                let mut paths = self.snapshot_paths();
                let seen: HashSet<&Path> = paths.iter().copied().collect();
                for path in self.history.launch_changes() {
                    if !seen.contains(path.as_path()) {
                        paths.push(path.as_path());
                    }
                }
                paths
            }
        }
    }

    // Files with at least one snapshot up to the playhead, newest first.
    fn snapshot_paths(&self) -> Vec<&Path> {
        if self.history.snapshots.is_empty() {
            return Vec::new();
        }
        self.history.files_at(self.playhead_id())
    }

    // Jump to the newest snapshot and show its file from the top.
    fn follow_newest(&mut self) {
        self.playhead = self.history.snapshots.len().saturating_sub(1);
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn go_live(&mut self) {
        self.live = true;
        self.follow_newest();
    }

    // Snapshot ids start at 1 but the playhead is an index from 0.
    // The history helpers want an id, so convert here, in one place.
    pub fn playhead_id(&self) -> usize {
        self.playhead + 1
    }

    // The snapshot under the playhead (None while history is empty).
    pub fn playhead_snapshot(&self) -> Option<&Snapshot> {
        self.history.snapshots.get(self.playhead)
    }

    // How many snapshots are newer than the playhead.
    pub fn newer_count(&self) -> usize {
        self.history
            .snapshots
            .len()
            .saturating_sub(self.playhead + 1)
    }

    // The file list as of the playhead, with totals. Recomputed on demand;
    // the UI calls this every frame (immediate mode).
    // The file list as of the playhead, with totals. Recomputed on demand;
    // the UI calls this every frame (immediate mode).
    pub fn files(&self) -> Vec<FileEntry> {
        // Turn mode: only files touched in this turn, with turn-level totals.
        if self.mode == CompareMode::Turn {
            return self.turn_summary().map(|s| s.files).unwrap_or_default();
        }
        let p = self.playhead_id();
        let session = self.mode == CompareMode::Session;
        self.listed_paths()
            .into_iter()
            .map(|path| {
                // The file's contents as of the playhead (None if deleted by then).
                let now = self.history.contents_at(path, p);
                // Session totals count from the baseline (HEAD in git mode);
                // step mode counts from what was on disk at launch.
                let from = if session {
                    self.history.baseline_of(path)
                } else {
                    self.history.start_of(path)
                };
                let d = diff_text(from.unwrap_or(""), now.unwrap_or(""));
                let deleted = from.is_some() && now.is_none();
                FileEntry {
                    path: path.to_path_buf(),
                    added: d.added,
                    removed: d.removed,
                    // Listed only because it differed at launch: no snapshot.
                    pre_existing: session && self.history.latest_for(path, p).is_none(),
                    risks: risk::assess(path, &d, deleted),
                }
            })
            .collect()
    }

    // The selected file as of the playhead, diffed according to the mode.
    pub fn current_diff(&self) -> Option<CurrentDiff> {
        let p = self.playhead_id();
        let paths = self.listed_paths();
        let path = *paths.get(self.selected)?;
        let snap = self.history.latest_for(path, p);
        // What we compare depends on the mode:
        //  Step:    the snapshot against the one just before it.
        //  Turn:    as of the playhead against just before the turn started.
        //  Session: as of the playhead against the baseline.
        let (old, new, id, kind) = match (self.mode, snap, self.playhead_turn()) {
            (CompareMode::Turn, Some(snap), Some(turn)) => (
                self.history.contents_at(path, turn.first),
                self.history.contents_at(path, p),
                Some(snap.id),
                snap.kind,
            ),
            (CompareMode::Session, snap, _) => {
                let old = self.history.baseline_of(path);
                let new = self.history.contents_at(path, p);
                // A pre-existing change has no snapshot, so work out its
                // kind from the two sides.
                let kind = match (snap, old, new) {
                    (Some(snap), _, _) => snap.kind,
                    (None, None, Some(_)) => ChangeKind::Created,
                    (None, Some(_), None) => ChangeKind::Deleted,
                    (None, _, _) => ChangeKind::Modified,
                };
                (old, new, snap.map(|s| s.id), kind)
            }
            (CompareMode::Step, Some(snap), _) => (
                self.history.before(snap.id),
                snap.contents.as_deref(),
                Some(snap.id),
                snap.kind,
            ),
            _ => return None,
        };
        let diff = diff_text(old.unwrap_or(""), new.unwrap_or(""));
        let risks = risk::assess(path, &diff, old.is_some() && new.is_none());
        Some(CurrentDiff {
            path: path.to_path_buf(),
            id,
            offline: snap.is_some_and(|s| s.offline),
            kind,
            mode: self.mode,
            turn: self.turn_position(),
            diff,
            risks,
            restored_from: snap.and_then(|s| s.restored_from),
        })
    }

    // ---- key handling: one method per action ----

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // The restore confirmation is modal too: `y` confirms, any other key
        // cancels (Ctrl+C still quits), like the help popup just below.
        if let Some(pending) = self.pending_restore.take() {
            match key.code {
                KeyCode::Char('y') => self.apply_restore(pending),
                KeyCode::Char('c') if ctrl => self.quit(),
                _ => {} // cancelled: `pending` is already dropped
            }
            return;
        }
        // Same for the rewind-everything confirmation.
        if let Some(pending) = self.pending_rewind.take() {
            match key.code {
                KeyCode::Char('y') => self.apply_rewind(pending),
                KeyCode::Char('c') if ctrl => self.quit(),
                _ => {} // cancelled
            }
            return;
        }
        // While the help popup is open, any key just closes it
        // (Ctrl+C still quits).
        if self.show_help {
            self.show_help = false;
            if matches!(key.code, KeyCode::Char('c') if ctrl) {
                self.quit();
            }
            return;
        }
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit(),
            KeyCode::Char('q') => self.quit(),
            // Esc closes the file-list overlay first; only then does it quit.
            KeyCode::Esc if self.show_files => self.show_files = false,
            KeyCode::Esc => self.quit(),
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Tab => self.show_files = !self.show_files,
            KeyCode::Char('v') => self.cycle_mode(),
            KeyCode::Char('[') => self.prev_turn(),
            KeyCode::Char(']') => self.next_turn(),
            KeyCode::Down => self.select_next(),
            KeyCode::Up => self.select_prev(),
            KeyCode::Left if shift => self.playhead_back(JUMP),
            KeyCode::Right if shift => self.playhead_forward(JUMP),
            KeyCode::Left => self.playhead_back(1),
            KeyCode::Right => self.playhead_forward(1),
            KeyCode::Char('H') => self.playhead_back(JUMP),
            KeyCode::Char('L') | KeyCode::End => self.go_live(),
            KeyCode::Home => self.playhead_back(usize::MAX), // clamped to the oldest
            KeyCode::Char('j') => self.scroll_down(1),
            KeyCode::Char('k') => self.scroll_up(1),
            KeyCode::PageDown => self.scroll_down(10),
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::Char('g') => self.scroll = 0,
            KeyCode::Char('m') => self.toggle_reviewed(),
            KeyCode::Char('M') => self.mark_turn_reviewed(),
            KeyCode::Char('n') => self.next_unreviewed(),
            KeyCode::Char('!') => self.next_flagged(),
            KeyCode::Char('d') => self.toggle_dismissed(),
            KeyCode::Char('r') => self.start_restore(),
            KeyCode::Char('R') => self.start_rewind(),
            _ => {}
        }
    }

    // ---- review marks ----

    // The mark for `path` as it is at the playhead.
    fn mark_for(&self, path: &Path) -> Mark {
        Mark::of(path, self.history.contents_at(path, self.playhead_id()))
    }

    // Has this file, as it is at the playhead, been marked as reviewed?
    pub fn is_reviewed(&self, path: &Path) -> bool {
        self.reviews.is_reviewed(&self.mark_for(path))
    }

    // (reviewed, total) for the files in the list right now.
    pub fn review_counts(&self) -> (usize, usize) {
        let paths = self.listed_paths();
        let done = paths.iter().filter(|p| self.is_reviewed(p)).count();
        (done, paths.len())
    }

    // Record a change to the marks: in memory now, on disk soon (main.rs
    // collects `mark_events` with `take_mark_events` and hands them to the saver).
    fn set_reviewed(&mut self, mark: Mark, reviewed: bool) {
        let event = MarkEvent::now(mark, reviewed);
        self.reviews.apply(&event);
        self.mark_events.push(event);
    }

    // Hand over the marks changed since the last call. `std::mem::take`
    // swaps in an empty Vec and gives us the old one, without copying it.
    pub fn take_mark_events(&mut self) -> Vec<MarkEvent> {
        std::mem::take(&mut self.mark_events)
    }

    // `m`: mark the selected file reviewed, or take the mark away again.
    pub fn toggle_reviewed(&mut self) {
        let Some(path) = self
            .listed_paths()
            .get(self.selected)
            .map(|p| p.to_path_buf())
        else {
            return;
        };
        let mark = self.mark_for(&path);
        let reviewed = !self.reviews.is_reviewed(&mark);
        self.set_reviewed(mark, reviewed);
    }

    // `M`: mark every file of the playhead's turn as reviewed, as they are
    // at the playhead. "I've looked at everything the AI did in this step."
    pub fn mark_turn_reviewed(&mut self) {
        let Some(turn) = self.playhead_turn() else {
            return;
        };
        // Collect owned paths first: `files_touched` borrows `self.history`,
        // and `set_reviewed` needs `&mut self`. Both at once isn't allowed.
        let paths: Vec<PathBuf> = turns::files_touched(&self.history, &turn, self.playhead)
            .into_iter()
            .map(Path::to_path_buf)
            .collect();
        let mut newly = 0;
        for path in &paths {
            let mark = self.mark_for(path);
            if !self.reviews.is_reviewed(&mark) {
                self.set_reviewed(mark, true);
                newly += 1;
            }
        }
        let (n, total) = self.turn_position().unwrap_or((1, 1));
        let text = if newly == 0 {
            format!("turn {n}/{total}: already reviewed")
        } else {
            format!(
                "turn {n}/{total}: marked {} as reviewed",
                plural::count(newly, "file")
            )
        };
        self.set_notice(text, false);
    }

    // `n`: select the next file in the list that isn't reviewed yet,
    // wrapping around to the top.
    pub fn next_unreviewed(&mut self) {
        let paths = self.listed_paths();
        let count = paths.len();
        // Look at the rows after the selected one first, then wrap: offsets
        // 1, 2, ... count (the last one is the selected row itself).
        let found = (1..=count)
            .map(|offset| (self.selected + offset) % count)
            .find(|&row| !self.is_reviewed(paths[row]));
        match found {
            Some(row) => {
                self.selected = row;
                self.scroll = 0;
            }
            None if count > 0 => self.set_notice("every file here is reviewed".to_string(), false),
            None => {}
        }
    }

    // Were this file's risk flags dismissed (`d`) for its version at the playhead?
    pub fn flags_dismissed(&self, path: &Path) -> bool {
        self.reviews.is_dismissed(&self.mark_for(path))
    }

    // `d`: dismiss the selected file's risk flags, or bring them back. Only
    // for a file that has flags, so a stray `d` does nothing.
    pub fn toggle_dismissed(&mut self) {
        let files = self.files();
        let Some(file) = files.get(self.selected) else {
            return;
        };
        if file.risks.is_empty() {
            return;
        }
        let mark = self.mark_for(&file.path);
        let on = !self.reviews.is_dismissed(&mark);
        let event = MarkEvent::of_kind(MarkKind::FlagsDismissed, mark, on);
        self.reviews.apply(&event);
        self.mark_events.push(event);
        let text = if on {
            "flags dismissed for this version (d to undo)"
        } else {
            "flags back"
        };
        self.set_notice(text.to_string(), false);
    }

    // `!`: select the next file in the list with a risk flag that hasn't been
    // dismissed, wrapping around.
    pub fn next_flagged(&mut self) {
        let files = self.files();
        let count = files.len();
        let found = (1..=count)
            .map(|offset| (self.selected + offset) % count)
            .find(|&row| !files[row].risks.is_empty() && !self.flags_dismissed(&files[row].path));
        match found {
            Some(row) => {
                self.selected = row;
                self.scroll = 0;
            }
            None if count > 0 => self.set_notice("no flagged files here".to_string(), false),
            None => {}
        }
    }

    // ---- restore (`r`) ----

    // `r`: work out what restoring the selected file would do, and open the
    // confirmation popup for it. Never writes anything by itself; see
    // `apply_restore` for that. Reads the real file on disk to decide, since
    // it can differ from what History remembers (an edit made outside
    // difftrail, say).
    pub fn start_restore(&mut self) {
        let Some(path) = self
            .listed_paths()
            .get(self.selected)
            .map(|p| p.to_path_buf())
        else {
            return;
        };
        let Some((target, from_id)) = self
            .history
            .restore_candidate(&path, self.playhead_id())
            .map(|(text, id)| (text.to_string(), id))
        else {
            self.set_notice("nothing to restore".to_string(), false);
            return;
        };
        let what = match restore::read(&self.root, &path) {
            OnDisk::Text(current) if current == target => {
                self.set_notice(format!("already matches {}", version_label(from_id)), false);
                return;
            }
            OnDisk::Text(current) => {
                let d = diff_text(&current, &target);
                format!("+{} -{} lines", d.added, d.removed)
            }
            OnDisk::Missing => "re-create deleted file".to_string(),
            OnDisk::Unreadable => "overwrite".to_string(),
        };
        self.pending_restore = Some(PendingRestore {
            path,
            from_id,
            target,
            what,
        });
    }

    // `y` on the restore popup: write the file, then record it as its own
    // labeled snapshot (so the diff header and timeline can say where it
    // came from), and jump to it live. The watcher will notice the same
    // write on disk afterwards, but by then History already has these
    // contents as the latest, so it is ignored as "no change": one restore
    // makes exactly one snapshot.
    fn apply_restore(&mut self, pending: PendingRestore) {
        if let Err(e) = restore::write_file(&self.root, &pending.path, &pending.target) {
            self.set_notice(format!("restore failed: {e}"), true);
            return;
        }
        self.history
            .record_restore(&pending.path, Some(pending.target), pending.from_id);
        self.go_live();
    }

    // ---- rewind everything (`R`) ----

    // `R`: plan putting every file back to how it was at the playhead and
    // open the confirmation popup. Like `start_restore`, it writes nothing.
    pub fn start_rewind(&mut self) {
        if self.history.snapshots.is_empty() {
            self.set_notice("nothing to rewind".to_string(), false);
            return;
        }
        let playhead_id = self.playhead_id();
        // Read the real files from disk, since they can differ from History.
        let files = restore::plan_rewind(&self.history, playhead_id, |path| {
            restore::read(&self.root, path)
        });
        if files.is_empty() {
            self.set_notice(
                format!("already matches {}", version_label(playhead_id)),
                false,
            );
            return;
        }
        self.pending_rewind = Some(PendingRewind { playhead_id, files });
    }

    // `y` on the rewind popup: write or delete each planned file and record
    // each as its own "restored from" snapshot. One file failing doesn't stop
    // the rest; the failures are reported together at the end in a red notice.
    fn apply_rewind(&mut self, pending: PendingRewind) {
        let total = pending.files.len();
        let mut done = 0;
        let mut failures: Vec<String> = Vec::new();
        for file in pending.files {
            // `Some(text)`: put the text back. `None`: delete the file.
            let (result, verb) = match &file.target {
                Some(text) => (restore::write_file(&self.root, &file.path, text), "write"),
                None => (restore::delete_file(&self.root, &file.path), "delete"),
            };
            match result {
                Ok(()) => {
                    // As in `apply_restore`, the watcher's later sighting of
                    // the same change is ignored as "no change".
                    self.history
                        .record_restore(&file.path, file.target, pending.playhead_id);
                    done += 1;
                }
                Err(e) => failures.push(format!("could not {verb} {}: {e}", file.path.display())),
            }
        }
        self.go_live();
        if failures.is_empty() {
            self.set_notice(
                format!(
                    "rewound {} to {}",
                    plural::count(total, "file"),
                    version_label(pending.playhead_id)
                ),
                false,
            );
        } else {
            self.set_notice(
                format!(
                    "rewound {done} of {}; {}",
                    plural::count(total, "file"),
                    failures.join("; ")
                ),
                true,
            );
        }
    }

    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    // step -> turn -> session -> step ...
    pub fn cycle_mode(&mut self) {
        self.mode = match self.mode {
            CompareMode::Step => CompareMode::Turn,
            CompareMode::Turn => CompareMode::Session,
            CompareMode::Session => CompareMode::Step,
        };
        // The file list can change with the mode (turn mode lists fewer
        // files), and so does the diff: start from the top.
        self.selected = 0;
        self.scroll = 0;
    }

    // `[`: jump to the last snapshot of the previous turn. Like going back
    // with ←, this pauses live mode.
    pub fn prev_turn(&mut self) {
        let Some(current) = self.playhead_turn() else {
            return;
        };
        if current.index == 0 {
            return; // already in the first turn
        }
        if let Some(previous) = self.turns().get(current.index - 1) {
            self.live = false;
            self.set_playhead(previous.last);
        }
    }

    // `]`: jump to the last snapshot of the next turn. In the last turn that
    // is the newest snapshot, and reaching the newest resumes live mode.
    pub fn next_turn(&mut self) {
        let all = self.turns();
        let Some(current) = turns::turn_of(&all, self.playhead) else {
            return;
        };
        let target = all.get(current.index + 1).unwrap_or(current).last;
        self.set_playhead(target);
        if self.playhead == self.history.snapshots.len().saturating_sub(1) {
            self.live = true;
        }
    }

    pub fn select_next(&mut self) {
        let count = self.listed_paths().len();
        if self.selected + 1 < count {
            self.selected += 1;
            self.scroll = 0; // a different file: start at its top
        }
    }

    pub fn select_prev(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.scroll = 0;
        }
    }

    // Going back in time pauses live mode (if there is any history to go back in).
    pub fn playhead_back(&mut self, n: usize) {
        if self.history.snapshots.is_empty() {
            return;
        }
        self.live = false;
        self.set_playhead(self.playhead.saturating_sub(n));
    }

    // Reaching the newest snapshot resumes live mode.
    pub fn playhead_forward(&mut self, n: usize) {
        self.set_playhead(self.playhead.saturating_add(n));
        let newest = self.history.snapshots.len().saturating_sub(1);
        if !self.history.snapshots.is_empty() && self.playhead == newest {
            self.live = true;
        }
    }

    // Every playhead move goes through here, so the bounds live in one place.
    pub fn set_playhead(&mut self, to: usize) {
        let last = self.history.snapshots.len().saturating_sub(1);
        let to = to.min(last);
        if to != self.playhead {
            self.playhead = to;
            // The file of snapshot `p` is always the most recently changed
            // file as of `p`, i.e. row 0. Select it and show its diff.
            self.selected = 0;
            self.scroll = 0;
        }
    }

    pub fn scroll_down(&mut self, lines: u16) {
        let max = self
            .current_diff()
            // The risk lines sit above the diff, so they count too.
            .map(|d| (d.risks.len() + d.diff.rendered_lines()).saturating_sub(1))
            .unwrap_or(0);
        let max = u16::try_from(max).unwrap_or(u16::MAX);
        self.scroll = self.scroll.saturating_add(lines).min(max);
    }

    pub fn scroll_up(&mut self, lines: u16) {
        self.scroll = self.scroll.saturating_sub(lines);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn shift(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    fn app_with_files() -> App {
        let mut h = History::new();
        for name in ["a.txt", "b.txt", "c.txt"] {
            let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
            h.record(Path::new(name), Some(text));
        }
        App::new(PathBuf::from("/proj"), h)
    }

    // 25 snapshots alternating between two files.
    fn app_with_many() -> App {
        let mut h = History::new();
        for i in 0..25 {
            let name = if i % 2 == 0 { "a.txt" } else { "b.txt" };
            h.record(Path::new(name), Some(format!("version {i}\n")));
        }
        App::new(PathBuf::from("/proj"), h)
    }

    #[test]
    fn selection_stays_in_bounds() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Up)); // already at top
        assert_eq!(app.selected, 0);
        for _ in 0..10 {
            app.handle_key(key(KeyCode::Down));
        }
        assert_eq!(app.selected, 2); // last of 3 files
    }

    #[test]
    fn everything_is_safe_with_no_snapshots() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        for k in [
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
        ] {
            app.handle_key(key(k));
        }
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!((app.selected, app.scroll, app.playhead), (0, 0, 0));
        assert!(app.files().is_empty());
        assert!(app.current_diff().is_none());
    }

    #[test]
    fn scroll_resets_when_selection_changes() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::PageDown));
        assert!(app.scroll > 0);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn scroll_is_clamped_and_g_goes_to_top() {
        let mut app = app_with_files();
        for _ in 0..20 {
            app.handle_key(key(KeyCode::PageDown));
        }
        // 1 header + 30 added lines = 31 rows; last scroll position is 30.
        assert_eq!(app.scroll, 30);
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.scroll, 0);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn quit_keys() {
        for k in [
            key(KeyCode::Char('q')),
            key(KeyCode::Esc),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = app_with_files();
            app.handle_key(k);
            assert!(app.should_quit);
        }
    }

    #[test]
    fn playhead_starts_at_newest_and_stays_in_bounds() {
        let mut app = app_with_many();
        assert_eq!(app.playhead, 24);
        app.handle_key(key(KeyCode::Right)); // already at the end
        assert_eq!(app.playhead, 24);
        app.handle_key(shift(KeyCode::Left));
        assert_eq!(app.playhead, 14);
        app.handle_key(key(KeyCode::Char('H')));
        assert_eq!(app.playhead, 4);
        app.handle_key(key(KeyCode::Char('H'))); // would go below 0
        assert_eq!(app.playhead, 0);
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.playhead, 0);
        app.handle_key(shift(KeyCode::Right));
        assert_eq!(app.playhead, 10);
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.playhead, 24);
        app.handle_key(key(KeyCode::Home));
        assert_eq!(app.playhead, 0);
    }

    #[test]
    fn moving_the_playhead_selects_that_snapshots_file() {
        let mut app = app_with_many(); // even index = a.txt, odd = b.txt
        app.handle_key(key(KeyCode::Down)); // pick the other file
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected, 1);
        app.handle_key(key(KeyCode::Left)); // playhead 23 = b.txt
        assert_eq!((app.selected, app.scroll), (0, 0));
        let cur = app.current_diff().unwrap();
        assert_eq!(cur.path, PathBuf::from("b.txt"));
        assert_eq!(cur.id, Some(24)); // snapshot id = playhead + 1
        app.handle_key(key(KeyCode::Left)); // playhead 22 = a.txt
        assert_eq!(app.current_diff().unwrap().path, PathBuf::from("a.txt"));
    }

    #[test]
    fn picking_another_file_shows_its_latest_as_of_playhead() {
        let mut app = app_with_many();
        app.set_playhead(10); // snapshot id 11, a.txt; b.txt's newest is id 10
        app.handle_key(key(KeyCode::Down));
        let cur = app.current_diff().unwrap();
        assert_eq!(cur.path, PathBuf::from("b.txt"));
        assert_eq!(cur.id, Some(10));
    }

    #[test]
    fn file_list_only_has_files_changed_up_to_playhead() {
        let mut app = app_with_files();
        app.set_playhead(0);
        let names: Vec<_> = app.files().iter().map(|f| f.path.clone()).collect();
        assert_eq!(names, [PathBuf::from("a.txt")]);
        assert_eq!(app.newer_count(), 2);
    }

    #[test]
    fn new_snapshots_do_not_move_the_playhead() {
        let mut app = app_with_files();
        app.set_playhead(1);
        app.live = false;
        app.apply(WatchMsg::Changed("d.txt".into(), Some("x".into())));
        assert_eq!(app.playhead, 1);
        assert_eq!(app.newer_count(), 2);
    }

    fn change(app: &mut App, name: &str, text: &str) -> bool {
        app.apply(WatchMsg::Changed(name.into(), Some(text.into())))
    }

    #[test]
    fn live_follows_new_snapshots() {
        let mut app = App::loading(PathBuf::from("/proj"));
        assert!(app.live);
        change(&mut app, "a.txt", "1");
        change(&mut app, "b.txt", "1");
        change(&mut app, "a.txt", "2");
        assert_eq!(app.playhead, 2);
        assert_eq!(app.newer_count(), 0);
        // It also selects the new file and resets scroll.
        app.select_next();
        app.scroll = 3;
        change(&mut app, "c.txt", "1");
        assert_eq!((app.playhead, app.selected, app.scroll), (3, 0, 0));
        assert_eq!(app.current_diff().unwrap().path, PathBuf::from("c.txt"));
    }

    #[test]
    fn left_pauses_and_badge_counts_new_snapshots() {
        let mut app = App::loading(PathBuf::from("/proj"));
        change(&mut app, "a.txt", "1");
        change(&mut app, "b.txt", "1");
        app.handle_key(key(KeyCode::Left));
        assert!(!app.live);
        assert_eq!(app.playhead, 0);
        change(&mut app, "c.txt", "1");
        change(&mut app, "d.txt", "1");
        assert_eq!(app.playhead, 0); // didn't follow
        assert_eq!(app.newer_count(), 3);
    }

    #[test]
    fn every_pausing_key_pauses() {
        for k in [
            key(KeyCode::Left),
            shift(KeyCode::Left),
            key(KeyCode::Char('H')),
            key(KeyCode::Home),
        ] {
            let mut app = app_with_many();
            app.handle_key(k);
            assert!(!app.live, "{k:?}");
        }
    }

    #[test]
    fn l_and_end_resume_and_jump_to_newest() {
        for k in [key(KeyCode::Char('L')), key(KeyCode::End)] {
            let mut app = app_with_many();
            app.handle_key(key(KeyCode::Home));
            app.handle_key(k);
            assert!(app.live);
            assert_eq!(app.playhead, 24);
        }
    }

    #[test]
    fn right_onto_newest_resumes_but_not_before() {
        let mut app = app_with_many();
        app.handle_key(shift(KeyCode::Left)); // 14, paused
        app.handle_key(shift(KeyCode::Right)); // 24: the newest
        assert_eq!(app.playhead, 24);
        assert!(app.live);

        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Right)); // 1: still far away
        assert!(!app.live);
    }

    #[test]
    fn pausing_with_no_history_does_not_get_stuck() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.handle_key(key(KeyCode::Left));
        assert!(app.live);
        change(&mut app, "a.txt", "1");
        change(&mut app, "b.txt", "1");
        assert_eq!(app.playhead, 1);
    }

    #[test]
    fn applying_a_message_sequence() {
        let mut app = App::loading(PathBuf::from("/proj"));
        assert!(!app.baseline_done);

        assert!(app.apply(WatchMsg::StartFile("a.txt".into(), "one\n".into())));
        assert!(app.apply(WatchMsg::StartFile("b.txt".into(), "two\n".into())));
        assert_eq!(app.baseline_files, 2);
        assert!(app.apply(WatchMsg::BaselineDone {
            files: 2,
            source: crate::snapshot::BaselineSource::Start,
            note: None
        }));
        assert!(app.baseline_done);
        assert!(app.history.snapshots.is_empty());

        // Same as the baseline: nothing recorded, no redraw needed.
        assert!(!change(&mut app, "a.txt", "one\n"));
        // A real edit is recorded and diffed against the baseline.
        assert!(change(&mut app, "a.txt", "ONE\n"));
        let cur = app.current_diff().unwrap();
        assert_eq!((cur.id, cur.diff.added, cur.diff.removed), (Some(1), 1, 1));
        // Deleting an unknown file doesn't redraw.
        assert!(!app.apply(WatchMsg::Changed("ghost.txt".into(), None)));
        // Deleting a known one does.
        assert!(app.apply(WatchMsg::Changed("b.txt".into(), None)));
        assert_eq!(app.history.snapshots.len(), 2);
        assert_eq!(app.current_diff().unwrap().kind, ChangeKind::Deleted);
    }

    #[test]
    fn errors_and_skips_become_notices_then_expire() {
        let mut app = App::loading(PathBuf::from("/proj"));
        assert!(app.apply(WatchMsg::Error("boom".into())));
        let n = app.notice.as_ref().unwrap();
        assert!(n.is_error && n.text == "boom");
        assert!(!app.tick()); // too soon to expire

        assert!(app.apply(WatchMsg::Skipped("img.png".into())));
        let n = app.notice.as_ref().unwrap();
        assert!(!n.is_error);
        assert_eq!(n.text, "skipped binary/large: img.png");

        // Pretend it appeared 6 seconds ago.
        let past = Instant::now().checked_sub(Duration::from_secs(6)).unwrap();
        app.notice.as_mut().unwrap().since = past;
        assert!(app.tick());
        assert!(app.notice.is_none());
    }

    #[test]
    fn v_toggles_between_step_and_session_diffs() {
        let mut h = History::new();
        h.set_start(PathBuf::from("a.txt"), "1\n2\n3\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.txt"), Some("1\nTWO\n3\n".into())); // #1
        h.record(Path::new("a.txt"), Some("1\nTWO\nTHREE\n".into())); // #2
        let mut app = App::new(PathBuf::from("/proj"), h);

        // Step: only what snapshot #2 changed.
        let step = app.current_diff().unwrap();
        assert_eq!(step.mode, CompareMode::Step);
        assert_eq!((step.diff.added, step.diff.removed), (1, 1));

        app.scroll = 2;
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('v'))); // step -> turn -> session
        assert_eq!((app.mode, app.scroll), (CompareMode::Session, 0));
        // Session: both edits against the baseline.
        let session = app.current_diff().unwrap();
        assert_eq!((session.diff.added, session.diff.removed), (2, 2));
        assert_eq!(session.id, Some(2));

        // Session mode follows the playhead: as of #1 only one line differs.
        app.set_playhead(0);
        let session = app.current_diff().unwrap();
        assert_eq!((session.diff.added, session.diff.removed), (1, 1));

        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.mode, CompareMode::Step);
    }

    #[test]
    fn session_mode_for_created_and_deleted_files() {
        let mut h = History::new();
        h.set_start(PathBuf::from("old.txt"), "a\nb\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("new.txt"), Some("x\n".into())); // #1
        h.record(Path::new("old.txt"), None); // #2
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('v')));
        let d = app.current_diff().unwrap(); // old.txt deleted
        assert_eq!((d.diff.added, d.diff.removed), (0, 2));
        app.select_next(); // new.txt: created this session
        let d = app.current_diff().unwrap();
        assert_eq!((d.diff.added, d.diff.removed), (1, 0));
    }

    #[test]
    fn help_opens_with_question_mark_and_any_key_closes_it() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        // `q` closes the popup but does not quit, and does nothing else.
        let before = (app.selected, app.playhead);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.show_help && !app.should_quit);
        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(key(KeyCode::Down)); // a movement key is swallowed too
        assert!(!app.show_help);
        assert_eq!((app.selected, app.playhead), before);
        // Ctrl+C still quits from the popup.
        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn tab_toggles_file_overlay_and_esc_closes_it_before_quitting() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Tab));
        assert!(app.show_files);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_files && !app.should_quit);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.should_quit);
    }

    // ---- turns ----

    // Five snapshots in three turns (seconds: 0 | 10 11 12 | 30), with a
    // baseline for a.rs. Snapshot indexes: 0 | 1 2 3 | 4.
    fn turns_app() -> App {
        let mut h = History::new();
        h.set_start(PathBuf::from("a.rs"), "1\n2\n3\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.rs"), Some("1\nTWO\n3\n".into()));
        h.record(Path::new("b.rs"), Some("new\n".into()));
        h.record(Path::new("a.rs"), Some("1\nTWO\n3\n4\n".into()));
        h.record(Path::new("a.rs"), Some("ONE\nTWO\n3\n4\n".into()));
        h.record(Path::new("c.rs"), Some("c\n".into()));
        let start = chrono::Local::now() - chrono::TimeDelta::seconds(600);
        for (snap, secs) in h.snapshots.iter_mut().zip([0, 10, 11, 12, 30]) {
            snap.time = start + chrono::TimeDelta::seconds(secs);
        }
        App::new(PathBuf::from("/proj"), h)
    }

    #[test]
    fn turns_follow_the_configured_gap() {
        let app = turns_app();
        assert_eq!(app.turns().len(), 3);
        assert_eq!(app.turn_position(), Some((3, 3)));
        // A 15 second gap merges the 10..12 burst with nothing, but joins the
        // first turn to it (10 s apart) and keeps 30 s apart.
        let app = turns_app().with_turn_gap(Duration::from_secs(15));
        assert_eq!(app.turns().len(), 2);
        // A tiny gap makes every snapshot its own turn.
        let app = turns_app().with_turn_gap(Duration::from_millis(1));
        assert_eq!(app.turns().len(), 5);
    }

    #[test]
    fn v_cycles_step_turn_session() {
        let mut app = turns_app();
        app.selected = 1;
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!((app.mode, app.selected), (CompareMode::Turn, 0));
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.mode, CompareMode::Session);
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.mode, CompareMode::Step);
    }

    #[test]
    fn turn_mode_lists_the_turns_files_with_turn_totals() {
        let mut app = turns_app();
        app.set_playhead(3); // snapshot #4, last of turn 2
        app.mode = CompareMode::Turn;

        let files = app.files();
        let rows: Vec<_> = files
            .iter()
            .map(|f| (f.path.to_str().unwrap(), f.added, f.removed))
            .collect();
        // a.rs: "1 TWO 3" -> "ONE TWO 3 4" is +2 -1. c.rs is another turn.
        assert_eq!(rows, [("a.rs", 2, 1), ("b.rs", 1, 0)]);

        let cur = app.current_diff().unwrap();
        assert_eq!(cur.turn, Some((2, 3)));
        assert_eq!(cur.mode, CompareMode::Turn);
        assert_eq!((cur.diff.added, cur.diff.removed), (2, 1));

        // The other file of the turn, picked with ↓.
        app.select_next();
        assert_eq!(app.current_diff().unwrap().path, PathBuf::from("b.rs"));
        app.select_next(); // c.rs is not listed: stays on the last row
        assert_eq!(app.selected, 1);

        // In step mode the same playhead shows all files so far and only the
        // last snapshot's change.
        app.mode = CompareMode::Step;
        app.selected = 0;
        assert_eq!(app.files().len(), 2);
        assert_eq!(app.current_diff().unwrap().diff.added, 1);
    }

    #[test]
    fn turn_mode_is_the_turn_so_far() {
        let mut app = turns_app();
        app.mode = CompareMode::Turn;
        app.set_playhead(1); // first snapshot of turn 2: only b.rs touched
        let rows: Vec<_> = app.files().iter().map(|f| f.path.clone()).collect();
        assert_eq!(rows, [PathBuf::from("b.rs")]);
        app.set_playhead(2); // a.rs joins, with only "4" added so far
        let files = app.files();
        assert_eq!(files[0].path, PathBuf::from("a.rs"));
        assert_eq!((files[0].added, files[0].removed), (1, 0));
    }

    #[test]
    fn brackets_jump_between_turns_pausing_and_resuming_live() {
        let mut app = turns_app();
        assert!(app.live && app.playhead == 4);

        app.handle_key(key(KeyCode::Char('['))); // last snapshot of turn 2
        assert_eq!((app.playhead, app.live), (3, false));
        app.handle_key(key(KeyCode::Char('['))); // turn 1
        assert_eq!(app.playhead, 0);
        app.handle_key(key(KeyCode::Char('['))); // no turn before: stays
        assert_eq!(app.playhead, 0);

        app.handle_key(key(KeyCode::Char(']'))); // last of turn 2, not newest
        assert_eq!((app.playhead, app.live), (3, false));
        app.handle_key(key(KeyCode::Char(']'))); // the newest: live again
        assert_eq!((app.playhead, app.live), (4, true));
        app.handle_key(key(KeyCode::Char(']'))); // nothing newer
        assert_eq!((app.playhead, app.live), (4, true));
    }

    #[test]
    fn brackets_from_the_middle_of_a_turn() {
        let mut app = turns_app();
        app.set_playhead(2); // middle of turn 2
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.playhead, 4); // turn 3 is the last turn: newest
        app.set_playhead(2);
        app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(app.playhead, 0);
        // Selection and scroll reset like any playhead move.
        assert_eq!((app.selected, app.scroll), (0, 0));
    }

    #[test]
    fn brackets_with_no_snapshots_do_nothing() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.handle_key(key(KeyCode::Char('[')));
        app.handle_key(key(KeyCode::Char(']')));
        assert!(app.live);
        assert_eq!(app.turn_position(), None);
    }

    #[test]
    fn editing_shows_while_the_newest_snapshot_is_younger_than_the_gap() {
        let mut app = turns_app(); // newest snapshot is 570 s old
        assert!(!app.is_editing());
        assert!(!app.tick());

        // A snapshot from one second ago: the turn is still in progress.
        let now = chrono::Local::now();
        app.history.snapshots.last_mut().unwrap().time = now - chrono::TimeDelta::seconds(1);
        assert!(app.is_editing());
        assert!(app.tick()); // it just switched on: redraw
        assert!(!app.tick()); // no change since

        // Paused: never "editing".
        app.live = false;
        assert!(!app.is_editing());
        assert!(app.tick()); // switched off: redraw
        app.live = true;

        // Once the gap has passed it switches off by itself.
        app.history.snapshots.last_mut().unwrap().time = now - chrono::TimeDelta::seconds(5);
        assert!(!app.is_editing());
        // A clock that went backwards is not "editing" and doesn't panic.
        app.history.snapshots.last_mut().unwrap().time = now + chrono::TimeDelta::seconds(500);
        assert!(!app.is_editing());
    }

    // ---- git baseline: pre-existing changes ----

    // On disk at launch: a.txt edited, c.txt untracked, d.txt same as HEAD;
    // b.txt is in HEAD but deleted from disk.
    fn git_app() -> App {
        use crate::snapshot::BaselineSource;
        let mut h = History::new();
        h.set_start("a.txt".into(), "edited\n".into());
        h.set_start("c.txt".into(), "untracked\n".into());
        h.set_start("d.txt".into(), "same\n".into());
        h.set_git_baseline("a.txt".into(), "committed\n".into());
        h.set_git_baseline("b.txt".into(), "was here\n".into());
        h.set_git_baseline("d.txt".into(), "same\n".into());
        h.finish_baseline(BaselineSource::Git {
            head: "a1b2c3d".into(),
        });
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.mode = CompareMode::Session;
        app
    }

    #[test]
    fn session_lists_pre_existing_changes_even_with_no_snapshots() {
        let mut app = git_app();
        assert!(app.history.snapshots.is_empty());
        let rows: Vec<_> = app
            .files()
            .iter()
            .map(|f| {
                (
                    f.path.to_str().unwrap().to_string(),
                    f.added,
                    f.removed,
                    f.pre_existing,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("a.txt".to_string(), 1, 1, true), // modified vs HEAD
                ("b.txt".to_string(), 0, 1, true), // deleted from disk
                ("c.txt".to_string(), 1, 0, true), // untracked: created
            ]
        );

        // Each one has a diff and a kind, but no snapshot.
        let kinds: Vec<_> = (0..3)
            .map(|i| {
                app.selected = i;
                let cur = app.current_diff().unwrap();
                assert_eq!(cur.id, None);
                cur.kind
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ChangeKind::Modified,
                ChangeKind::Deleted,
                ChangeKind::Created
            ]
        );
        // Navigation works over them.
        app.selected = 0;
        app.select_next();
        app.select_next();
        app.select_next();
        assert_eq!(app.selected, 2);
    }

    #[test]
    fn step_and_turn_modes_ignore_pre_existing_changes() {
        let mut app = git_app();
        app.mode = CompareMode::Step;
        assert!(app.files().is_empty());
        assert!(app.current_diff().is_none());
        app.mode = CompareMode::Turn;
        assert!(app.files().is_empty());
        assert!(app.current_diff().is_none());
    }

    #[test]
    fn a_file_changed_this_session_is_listed_once_and_not_marked_pre_existing() {
        let mut app = git_app();
        app.apply(WatchMsg::Changed(
            "a.txt".into(),
            Some("edited again\n".into()),
        ));
        app.apply(WatchMsg::Changed("new.txt".into(), Some("hello\n".into())));
        let files = app.files();
        let names: Vec<_> = files.iter().map(|f| f.path.to_str().unwrap()).collect();
        // Snapshot files first (newest first), then the untouched pre-existing ones.
        assert_eq!(names, ["new.txt", "a.txt", "b.txt", "c.txt"]);
        let marks: Vec<_> = files.iter().map(|f| f.pre_existing).collect();
        assert_eq!(marks, [false, false, true, true]);
        // a.txt's session totals are against HEAD, not against the disk at launch.
        let a = &files[1];
        assert_eq!((a.added, a.removed), (1, 1));
        let cur = {
            app.selected = 1;
            app.current_diff().unwrap()
        };
        assert_eq!(cur.id, Some(1));
        // Step mode: that same file's list total counts from the launch state.
        app.mode = CompareMode::Step;
        let step_a = app
            .files()
            .into_iter()
            .find(|f| f.path.as_path() == std::path::Path::new("a.txt"))
            .unwrap();
        assert_eq!((step_a.added, step_a.removed), (1, 1));
        assert!(!step_a.pre_existing);

        // Earlier on the timeline a.txt had no snapshot yet: it is back to
        // being a pre-existing change, shown as of the launch state.
        app.mode = CompareMode::Session;
        app.set_playhead(1); // only new.txt's snapshot... playhead 1 = snapshot #2
        app.set_playhead(0); // snapshot #1 = a.txt itself
        assert!(
            !app.files()
                .iter()
                .find(|f| f.path.as_path() == std::path::Path::new("a.txt"))
                .unwrap()
                .pre_existing
        );
    }

    #[test]
    fn baseline_done_sets_the_baseline_and_shows_the_note() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(WatchMsg::StartFile("a.txt".into(), "disk\n".into()));
        app.apply(WatchMsg::BaselineFile("a.txt".into(), "head\n".into()));
        assert_eq!((app.baseline_files, app.head_files), (1, 1));
        assert!(app.apply(WatchMsg::BaselineDone {
            files: 1,
            source: crate::snapshot::BaselineSource::Git {
                head: "abc1234".into()
            },
            note: None,
        }));
        assert_eq!(app.history.baseline_label(), "HEAD abc1234");
        assert!(app.notice.is_none());
        assert_eq!(app.history.launch_changes(), [PathBuf::from("a.txt")]);

        // A fallback comes with a note for the status bar.
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(WatchMsg::BaselineDone {
            files: 0,
            source: crate::snapshot::BaselineSource::Start,
            note: Some("git not found: using start baseline".into()),
        });
        assert_eq!(app.history.baseline_label(), "start");
        let n = app.notice.as_ref().unwrap();
        assert!(!n.is_error && n.text.contains("git not found"));
    }

    // A resumed App: two saved snapshots, then the worker's catch-up messages.
    fn resumed_app() -> App {
        let mut h = History::new();
        h.set_start(PathBuf::from("a.txt"), "one\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.txt"), Some("two\n".into()));
        h.record(Path::new("b.txt"), Some("bee\n".into()));
        App::new(PathBuf::from("/proj"), h)
    }

    #[test]
    fn offline_changes_become_flagged_snapshots_after_the_saved_ones() {
        let mut app = resumed_app();
        assert!(app.apply(WatchMsg::OfflineChanged(
            "a.txt".into(),
            Some("three\n".into())
        )));
        assert!(app.apply(WatchMsg::OfflineChanged("b.txt".into(), None)));
        // The same contents as the session ended with: nothing to record.
        assert!(!app.apply(WatchMsg::OfflineChanged(
            "a.txt".into(),
            Some("three\n".into())
        )));
        let flags: Vec<bool> = app.history.snapshots.iter().map(|s| s.offline).collect();
        assert_eq!(flags, [false, false, true, true]);
        // Live mode follows the newest, and the diff title can say "while closed".
        assert_eq!(app.playhead, 3);
        let cur = app.current_diff().unwrap();
        assert!(cur.offline);
        assert_eq!(cur.kind, ChangeKind::Deleted);
        app.set_playhead(1);
        assert!(!app.current_diff().unwrap().offline);
    }

    #[test]
    fn caught_up_says_how_many_changes_were_found_with_plural_words() {
        for (n, expect) in [
            (0, "resumed: 2 snapshots, no changes while closed"),
            (1, "resumed: 1 change while closed"),
            (3, "resumed: 3 changes while closed"),
        ] {
            let mut app = resumed_app();
            assert!(app.apply(WatchMsg::CaughtUp { changed: n }));
            assert_eq!(app.notice.as_ref().unwrap().text, expect);
        }
        let mut one = History::new();
        one.record(Path::new("a.txt"), Some("x".into()));
        let mut app = App::new(PathBuf::from("/p"), one);
        app.apply(WatchMsg::CaughtUp { changed: 0 });
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "resumed: 1 snapshot, no changes while closed"
        );
    }

    #[test]
    fn startup_notes_are_shown_together_and_a_later_note_is_added() {
        let mut app = resumed_app().with_notes(&[
            "added .difftrail/ to .git/info/exclude".to_string(),
            "HEAD moved since this session: a1b2c3d → e4f5a6b".to_string(),
        ]);
        app.apply(WatchMsg::CaughtUp { changed: 1 });
        let text = app.notice.as_ref().unwrap().text.clone();
        assert!(
            text.contains("added .difftrail/ to .git/info/exclude"),
            "{text}"
        );
        assert!(text.contains("a1b2c3d → e4f5a6b"), "{text}");
        assert!(text.ends_with("resumed: 1 change while closed"), "{text}");
    }

    #[test]
    fn an_offline_snapshot_does_not_count_as_editing() {
        let mut app = resumed_app();
        app.history.record(Path::new("z.txt"), Some("fresh".into()));
        assert!(app.is_editing()); // a live snapshot just now
        let mut app = resumed_app();
        app.apply(WatchMsg::OfflineChanged(
            "z.txt".into(),
            Some("found".into()),
        ));
        assert!(!app.is_editing());
    }

    // ---- review marks ----

    #[test]
    fn m_toggles_the_selected_file_and_queues_the_change_for_saving() {
        let mut app = app_with_files(); // c.txt, b.txt, a.txt (newest first)
        app.handle_key(key(KeyCode::Char('m')));
        assert!(app.is_reviewed(Path::new("c.txt")));
        assert!(!app.is_reviewed(Path::new("b.txt")));
        assert_eq!(app.review_counts(), (1, 3));
        app.handle_key(key(KeyCode::Char('m'))); // and off again
        assert!(!app.is_reviewed(Path::new("c.txt")));
        let events = app.take_mark_events();
        assert_eq!(events.len(), 2);
        assert!(events[0].reviewed && !events[1].reviewed);
        assert!(app.take_mark_events().is_empty(), "handed over only once");
    }

    #[test]
    fn a_new_edit_clears_the_mark_but_going_back_in_time_shows_it_again() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Char('m'))); // c.txt as of snapshot 3
        app.apply(WatchMsg::Changed("c.txt".into(), Some("changed\n".into())));
        assert!(!app.is_reviewed(Path::new("c.txt")), "the AI changed it");
        app.handle_key(key(KeyCode::Left)); // back to snapshot 3
        assert!(
            app.is_reviewed(Path::new("c.txt")),
            "that version was reviewed"
        );
    }

    #[test]
    fn n_jumps_to_the_next_unreviewed_file_and_wraps() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Down)); // b.txt
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.selected, 2); // a.txt
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.selected, 0); // wrapped to c.txt
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('n'))); // nothing left
        assert_eq!(app.selected, 0);
        assert!(app.notice.as_ref().unwrap().text.contains("every file"));
    }

    #[test]
    fn capital_m_marks_every_file_of_the_turn() {
        use chrono::TimeDelta;
        let mut h = History::new();
        h.record(Path::new("old.txt"), Some("1\n".into())); // turn 1
        h.record(Path::new("a.txt"), Some("1\n".into())); // turn 2
        h.record(Path::new("b.txt"), Some("1\n".into()));
        // Put a long pause before snapshot 2, so it starts a new turn.
        let t0 = h.snapshots[0].time;
        h.snapshots[1].time = t0 + TimeDelta::seconds(60);
        h.snapshots[2].time = t0 + TimeDelta::seconds(61);
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.handle_key(key(KeyCode::Char('M')));
        assert!(app.is_reviewed(Path::new("a.txt")));
        assert!(app.is_reviewed(Path::new("b.txt")));
        assert!(!app.is_reviewed(Path::new("old.txt")), "another turn");
        assert!(app.notice.as_ref().unwrap().text.contains("2 files"));
        app.handle_key(key(KeyCode::Char('M')));
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("already reviewed")
        );
        assert_eq!(app.take_mark_events().len(), 2);
    }

    #[test]
    fn review_keys_are_safe_with_no_snapshots() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        for c in ['m', 'M', 'n'] {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert!(app.take_mark_events().is_empty());
        assert_eq!(app.review_counts(), (0, 0));
    }

    #[test]
    fn bang_jumps_to_the_next_flagged_file() {
        let mut h = History::new();
        h.record(Path::new(".env"), Some("KEY=1\n".into()));
        h.record(Path::new("src/a.rs"), Some("fn a() {}\n".into()));
        h.record(Path::new("Cargo.toml"), Some("[package]\n".into()));
        let mut app = App::new(PathBuf::from("/proj"), h);
        // Newest first: Cargo.toml (flagged), src/a.rs, .env (flagged).
        let flagged: Vec<bool> = app.files().iter().map(|f| !f.risks.is_empty()).collect();
        assert_eq!(flagged, [true, false, true]);
        app.handle_key(key(KeyCode::Char('!')));
        assert_eq!(app.selected, 2);
        app.handle_key(key(KeyCode::Char('!')));
        assert_eq!(app.selected, 0, "wraps around");
        let diff = app.current_diff().unwrap();
        assert_eq!(diff.risks, [Risk::Dependencies]);
    }

    #[test]
    fn bang_says_so_when_nothing_is_flagged() {
        let mut app = app_with_files();
        app.handle_key(key(KeyCode::Char('!')));
        assert_eq!(app.selected, 0);
        assert!(app.notice.as_ref().unwrap().text.contains("no flagged"));
    }

    #[test]
    fn d_dismisses_a_files_flags_until_it_changes_again() {
        let mut h = History::new();
        h.record(Path::new("src/a.rs"), Some("fn a() {}\n".into()));
        h.record(Path::new("Cargo.toml"), Some("[package]\n".into()));
        let mut app = App::new(PathBuf::from("/proj"), h);
        // Row 0 is Cargo.toml (flagged). `d` dismisses it, so `!` finds nothing.
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.flags_dismissed(Path::new("Cargo.toml")));
        app.handle_key(key(KeyCode::Char('!')));
        assert!(app.notice.as_ref().unwrap().text.contains("no flagged"));
        let events = app.take_mark_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, MarkKind::FlagsDismissed);
        // A new edit brings the flag back.
        app.apply(WatchMsg::Changed(
            "Cargo.toml".into(),
            Some("[deps]\n".into()),
        ));
        assert!(!app.flags_dismissed(Path::new("Cargo.toml")));
        // `d` on a file without flags does nothing.
        app.handle_key(key(KeyCode::Down)); // src/a.rs
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.take_mark_events().is_empty());
    }

    // ---- restore (`r`) ----

    // a.txt: "one" (start) -> #1 "two" -> #2 "three". `root` is a real, empty
    // temp folder: restore actually touches disk, unlike the rest of App.
    fn restore_app(root: &Path) -> App {
        let mut h = History::new();
        h.set_start(PathBuf::from("a.txt"), "one\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.txt"), Some("two\n".into())); // #1
        h.record(Path::new("a.txt"), Some("three\n".into())); // #2
        App::new(root.to_path_buf(), h)
    }

    #[test]
    fn r_then_n_cancels_and_writes_nothing() {
        let root = crate::git::tests::temp("restore-cancel");
        fs::write(root.join("a.txt"), "three\n").unwrap();
        let mut app = restore_app(&root);
        app.set_playhead(0); // #1: "two"
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.pending_restore.is_some());
        app.handle_key(key(KeyCode::Char('n'))); // any key but `y` cancels
        assert!(app.pending_restore.is_none());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "three\n");
        assert_eq!(app.history.snapshots.len(), 2);
    }

    #[test]
    fn r_then_y_writes_and_records_one_snapshot_with_restored_from() {
        let root = crate::git::tests::temp("restore-confirm");
        fs::write(root.join("a.txt"), "three\n").unwrap();
        let mut app = restore_app(&root);
        app.set_playhead(0); // #1: "two"
        app.live = false;
        app.handle_key(key(KeyCode::Char('r')));
        let pending = app.pending_restore.as_ref().unwrap();
        assert_eq!(pending.from_id, 1);
        assert_eq!(pending.what, "+1 -1 lines");
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.pending_restore.is_none());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "two\n");
        assert_eq!(app.history.snapshots.len(), 3);
        let snap = app.history.snapshots.last().unwrap();
        assert_eq!(snap.restored_from, Some(1));
        assert_eq!(snap.contents.as_deref(), Some("two\n"));
        // Restoring goes live, so you see the result.
        assert!(app.live);
        assert_eq!(app.playhead, 2);
    }

    #[test]
    fn restoring_then_the_watcher_seeing_the_same_text_adds_no_second_snapshot() {
        let root = crate::git::tests::temp("restore-dedup");
        fs::write(root.join("a.txt"), "three\n").unwrap();
        let mut app = restore_app(&root);
        app.set_playhead(0); // #1: "two"
        app.handle_key(key(KeyCode::Char('r')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.history.snapshots.len(), 3);
        // The watcher notices the write afterwards and reports the same text.
        assert!(!app.apply(WatchMsg::Changed("a.txt".into(), Some("two\n".into()))));
        assert_eq!(app.history.snapshots.len(), 3, "still just one snapshot");
    }

    #[test]
    fn restore_undeletes_the_files_last_version() {
        let root = crate::git::tests::temp("restore-undelete");
        let mut h = History::new();
        h.record(Path::new("a.txt"), Some("one\n".into())); // #1
        h.record(Path::new("a.txt"), Some("two\n".into())); // #2
        h.record(Path::new("a.txt"), None); // #3: deleted
        let mut app = App::new(root.clone(), h); // the file is really gone too
        app.handle_key(key(KeyCode::Char('r')));
        let pending = app.pending_restore.as_ref().unwrap();
        assert_eq!(pending.from_id, 2);
        assert_eq!(pending.target, "two\n");
        assert_eq!(pending.what, "re-create deleted file");
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "two\n");
        let snap = app.history.snapshots.last().unwrap();
        assert_eq!(snap.kind, ChangeKind::Created);
        assert_eq!(snap.restored_from, Some(2));
    }

    #[test]
    fn restore_undeletes_the_launch_version_when_there_was_never_a_snapshot_with_contents() {
        let root = crate::git::tests::temp("restore-undelete-launch");
        let mut h = History::new();
        h.set_start(PathBuf::from("a.txt"), "launch\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        // Deleted right away: the only snapshot of a.txt is the delete
        // itself, so there is no snapshot id to undelete to, only the
        // launch version.
        h.record(Path::new("a.txt"), None); // #1
        let mut app = App::new(root.clone(), h); // the file is really gone too
        app.handle_key(key(KeyCode::Char('r')));
        let pending = app.pending_restore.as_ref().unwrap();
        assert_eq!(pending.from_id, 0);
        assert_eq!(pending.target, "launch\n");
        assert_eq!(pending.what, "re-create deleted file");
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "launch\n");
        let snap = app.history.snapshots.last().unwrap();
        assert_eq!(snap.kind, ChangeKind::Created);
        assert_eq!(snap.restored_from, Some(0));
    }

    #[test]
    fn restore_says_already_matches_and_writes_nothing() {
        let root = crate::git::tests::temp("restore-matches");
        fs::write(root.join("a.txt"), "two\n").unwrap();
        let mut app = restore_app(&root);
        app.set_playhead(0); // #1: "two", same as disk already
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.pending_restore.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("already matches #1")
        );
        assert_eq!(app.history.snapshots.len(), 2);
    }

    #[test]
    fn restore_says_nothing_to_restore_for_a_file_with_no_snapshot() {
        use crate::snapshot::BaselineSource;
        let root = crate::git::tests::temp("restore-no-snapshot");
        // Session mode, git baseline: b.txt is pre-existing (deleted from
        // disk before launch) and has no snapshot of its own.
        let mut h = History::new();
        h.set_start("a.txt".into(), "edited\n".into());
        h.set_git_baseline("a.txt".into(), "committed\n".into());
        h.set_git_baseline("b.txt".into(), "was here\n".into());
        h.finish_baseline(BaselineSource::Git {
            head: "a1b2c3d".into(),
        });
        let mut app = App::new(root, h);
        app.mode = CompareMode::Session;
        app.selected = 1; // b.txt
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.pending_restore.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("nothing to restore")
        );
    }

    // ---- rewind everything (`R`) ----

    // a.txt: start "one", #1 "two", #2 "three". b.txt: created at #3.
    // c.txt: start "keep", deleted at #4. Playhead on #1, the disk as the
    // history left it: so `R` should restore a, delete b and re-create c.
    fn rewind_app(root: &Path) -> App {
        let mut h = History::new();
        h.set_start(PathBuf::from("a.txt"), "one\n".into());
        h.set_start(PathBuf::from("c.txt"), "keep\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.txt"), Some("two\n".into())); // #1
        h.record(Path::new("a.txt"), Some("three\n".into())); // #2
        h.record(Path::new("b.txt"), Some("new\n".into())); // #3
        h.record(Path::new("c.txt"), None); // #4
        fs::write(root.join("a.txt"), "three\n").unwrap();
        fs::write(root.join("b.txt"), "new\n").unwrap();
        let mut app = App::new(root.to_path_buf(), h);
        app.set_playhead(0); // #1
        app.live = false;
        app
    }

    #[test]
    fn capital_r_then_n_writes_nothing() {
        let root = crate::git::tests::temp("difftrail-cancel");
        let mut app = rewind_app(&root);
        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.pending_rewind.as_ref().unwrap().files.len(), 3);
        app.handle_key(key(KeyCode::Char('n')));
        assert!(app.pending_rewind.is_none());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "three\n");
        assert!(root.join("b.txt").exists());
        assert!(!root.join("c.txt").exists());
        assert_eq!(app.history.snapshots.len(), 4);
    }

    #[test]
    fn capital_r_then_y_rewinds_every_file_with_one_snapshot_each() {
        let root = crate::git::tests::temp("difftrail-confirm");
        let mut app = rewind_app(&root);
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.pending_rewind.is_none());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "two\n");
        assert!(!root.join("b.txt").exists());
        assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), "keep\n");
        // One new snapshot per file, each labeled "restored from #1".
        assert_eq!(app.history.snapshots.len(), 7);
        let new = &app.history.snapshots[4..];
        assert!(new.iter().all(|s| s.restored_from == Some(1)));
        let kinds: Vec<(&str, ChangeKind)> = new
            .iter()
            .map(|s| (s.path.to_str().unwrap(), s.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("a.txt", ChangeKind::Modified),
                ("b.txt", ChangeKind::Deleted),
                ("c.txt", ChangeKind::Created),
            ]
        );
        // The watcher then reports the same changes: no extra snapshots.
        assert!(!app.apply(WatchMsg::Changed("b.txt".into(), None)));
        assert_eq!(app.history.snapshots.len(), 7);
        assert!(app.live);
        let notice = app.notice.as_ref().unwrap();
        assert!(!notice.is_error);
        assert_eq!(notice.text, "rewound 3 files to #1");
    }

    #[test]
    fn a_file_deleted_by_a_rewind_shows_as_deleted_and_r_brings_it_back() {
        let root = crate::git::tests::temp("difftrail-undo-delete");
        let mut app = rewind_app(&root);
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(key(KeyCode::Char('y')));
        // Select b.txt (deleted by the rewind) and look at its diff.
        let row = app
            .files()
            .iter()
            .position(|f| f.path == Path::new("b.txt"))
            .unwrap();
        app.selected = row;
        let current = app.current_diff().unwrap();
        assert_eq!(current.kind, ChangeKind::Deleted);
        assert_eq!(current.restored_from, Some(1));
        // `r` on it: re-create what the AI had made.
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(
            app.pending_restore.as_ref().unwrap().what,
            "re-create deleted file"
        );
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "new\n");
    }

    #[test]
    fn a_failing_file_does_not_stop_the_others_and_is_reported_in_red() {
        let root = crate::git::tests::temp("difftrail-partial");
        let mut h = History::new();
        h.record(Path::new("a.txt"), Some("one\n".into())); // #1
        h.record(Path::new("a.txt"), Some("two\n".into())); // #2
        h.record(Path::new("blocked/x.txt"), Some("x\n".into())); // #3
        h.record(Path::new("blocked/x.txt"), Some("y\n".into())); // #4
        h.record(Path::new("z.txt"), Some("z\n".into())); // #5
        fs::write(root.join("a.txt"), "two\n").unwrap();
        fs::write(root.join("z.txt"), "z\n").unwrap();
        // "blocked" is a plain file, so writing blocked/x.txt must fail.
        fs::write(root.join("blocked"), "i am a file").unwrap();
        let mut app = App::new(root.clone(), h);
        app.set_playhead(2); // #3
        app.live = false;
        app.handle_key(key(KeyCode::Char('R')));
        // Touched after #3: blocked/x.txt (its write will fail) and z.txt
        // (created later, so it gets deleted). a.txt isn't in the plan.
        assert_eq!(app.pending_rewind.as_ref().unwrap().files.len(), 2);
        app.handle_key(key(KeyCode::Char('y')));
        assert!(!root.join("z.txt").exists());
        let notice = app.notice.as_ref().unwrap();
        assert!(notice.is_error);
        assert!(
            notice
                .text
                .starts_with("rewound 1 of 2 files; could not write blocked/x.txt:"),
            "{}",
            notice.text
        );
        assert_eq!(app.history.snapshots.len(), 6, "one snapshot, for z.txt");
    }

    #[test]
    fn capital_r_says_already_matches_when_nothing_needs_changing() {
        let root = crate::git::tests::temp("difftrail-matches");
        let mut app = rewind_app(&root);
        app.go_live(); // the playhead is the newest snapshot: nothing is newer
        app.handle_key(key(KeyCode::Char('R')));
        assert!(app.pending_rewind.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("already matches #4")
        );
    }
}
