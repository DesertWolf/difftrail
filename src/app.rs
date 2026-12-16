// All the program's screen state lives in `App`. The UI code (ui.rs) only
// reads it; key presses and new snapshots are the only things that change it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::diff::{FileDiff, diff_text};
use crate::snapshot::{ChangeKind, History, Snapshot};
use crate::watcher::WatchMsg;

// How far Shift+arrow / H / L jump along the timeline.
const JUMP: usize = 10;
// How long a notice stays in the status bar.
const NOTICE_TTL: Duration = Duration::from_secs(5);

// What the diff pane compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareMode {
    // This snapshot against the one before it (what just changed).
    Step,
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
    pub show_help: bool,
    // On narrow terminals the file list is hidden; Tab shows it on top of the diff.
    pub show_files: bool,
    // Baseline loading progress, for the empty diff pane.
    pub baseline_done: bool,
    pub baseline_files: usize,
    // The latest message for the status bar and when it appeared; it fades
    // after NOTICE_TTL. Nothing may print while the UI is up, so every message
    // (errors, skipped files) comes through here.
    pub notice: Option<Notice>,
}

pub struct Notice {
    pub text: String,
    pub is_error: bool, // errors are shown in red, other notices dim
    pub since: Instant,
}

// One row of the file list.
pub struct FileEntry {
    pub path: PathBuf,
    pub added: usize, // totals up to the playhead, compared with the baseline
    pub removed: usize,
}

// What the right-hand pane shows.
pub struct CurrentDiff {
    pub path: PathBuf,
    pub id: usize,
    pub kind: ChangeKind,
    pub mode: CompareMode,
    pub diff: FileDiff,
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
            show_help: false,
            show_files: false,
            baseline_done: true,
            baseline_files: 0,
            notice: None,
        }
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
            WatchMsg::BaselineFile(path, text) => {
                self.history.set_baseline(path, text);
                self.baseline_files += 1;
                true
            }
            WatchMsg::BaselineDone(n) => {
                self.baseline_done = true;
                self.baseline_files = n;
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

    // Call once per loop pass. Clears an expired notice; true if it did.
    pub fn tick(&mut self) -> bool {
        match &self.notice {
            Some(n) if n.since.elapsed() >= NOTICE_TTL => {
                self.notice = None;
                true
            }
            _ => false,
        }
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
    pub fn files(&self) -> Vec<FileEntry> {
        if self.history.snapshots.is_empty() {
            return Vec::new();
        }
        let p = self.playhead_id();
        self.history
            .files_at(p)
            .into_iter()
            .map(|path| {
                // The file's contents as of the playhead (None if deleted by then).
                let now = self
                    .history
                    .latest_for(path, p)
                    .and_then(|s| s.contents.as_deref());
                let d = diff_text(
                    self.history.baseline_of(path).unwrap_or(""),
                    now.unwrap_or(""),
                );
                FileEntry {
                    path: path.to_path_buf(),
                    added: d.added,
                    removed: d.removed,
                }
            })
            .collect()
    }

    // The selected file as of the playhead: its newest snapshot with
    // id <= playhead, diffed against what came before it.
    pub fn current_diff(&self) -> Option<CurrentDiff> {
        if self.history.snapshots.is_empty() {
            return None;
        }
        let p = self.playhead_id();
        let files = self.history.files_at(p);
        let path = *files.get(self.selected)?;
        let snap = self.history.latest_for(path, p)?;
        // `Step` compares with what came just before this snapshot;
        // `Session` compares the file as of the playhead with its baseline.
        let (old, new) = match self.mode {
            CompareMode::Step => (self.history.before(snap.id), snap.contents.as_deref()),
            CompareMode::Session => (
                self.history.baseline_of(path),
                self.history.contents_at(path, p),
            ),
        };
        let diff = diff_text(old.unwrap_or(""), new.unwrap_or(""));
        Some(CurrentDiff {
            path: path.to_path_buf(),
            id: snap.id,
            kind: snap.kind,
            mode: self.mode,
            diff,
        })
    }

    // ---- key handling: one method per action ----

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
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
            KeyCode::Char('v') => self.toggle_mode(),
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
            _ => {}
        }
    }

    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            CompareMode::Step => CompareMode::Session,
            CompareMode::Session => CompareMode::Step,
        };
        self.scroll = 0; // a different diff: start at its top
    }

    pub fn select_next(&mut self) {
        let count = self.files().len();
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
            .map(|d| d.diff.rendered_lines().saturating_sub(1))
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
        assert_eq!(cur.id, 24); // snapshot id = playhead + 1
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
        assert_eq!(cur.id, 10);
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

        assert!(app.apply(WatchMsg::BaselineFile("a.txt".into(), "one\n".into())));
        assert!(app.apply(WatchMsg::BaselineFile("b.txt".into(), "two\n".into())));
        assert_eq!(app.baseline_files, 2);
        assert!(app.apply(WatchMsg::BaselineDone(2)));
        assert!(app.baseline_done);
        assert!(app.history.snapshots.is_empty());

        // Same as the baseline: nothing recorded, no redraw needed.
        assert!(!change(&mut app, "a.txt", "one\n"));
        // A real edit is recorded and diffed against the baseline.
        assert!(change(&mut app, "a.txt", "ONE\n"));
        let cur = app.current_diff().unwrap();
        assert_eq!((cur.id, cur.diff.added, cur.diff.removed), (1, 1, 1));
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
        h.set_baseline(PathBuf::from("a.txt"), "1\n2\n3\n".into());
        h.record(Path::new("a.txt"), Some("1\nTWO\n3\n".into())); // #1
        h.record(Path::new("a.txt"), Some("1\nTWO\nTHREE\n".into())); // #2
        let mut app = App::new(PathBuf::from("/proj"), h);

        // Step: only what snapshot #2 changed.
        let step = app.current_diff().unwrap();
        assert_eq!(step.mode, CompareMode::Step);
        assert_eq!((step.diff.added, step.diff.removed), (1, 1));

        app.scroll = 2;
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!((app.mode, app.scroll), (CompareMode::Session, 0));
        // Session: both edits against the baseline.
        let session = app.current_diff().unwrap();
        assert_eq!((session.diff.added, session.diff.removed), (2, 2));
        assert_eq!(session.id, 2);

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
        h.set_baseline(PathBuf::from("old.txt"), "a\nb\n".into());
        h.record(Path::new("new.txt"), Some("x\n".into())); // #1
        h.record(Path::new("old.txt"), None); // #2
        let mut app = App::new(PathBuf::from("/proj"), h);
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
}
