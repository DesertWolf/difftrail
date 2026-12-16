// All the program's screen state lives in `App`. The UI code (ui.rs) only
// reads it; key presses and new snapshots are the only things that change it.

use std::path::PathBuf;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::diff::{FileDiff, diff_text};
use crate::snapshot::{ChangeKind, History, Snapshot};

// How far Shift+arrow / H / L jump along the timeline.
const JUMP: usize = 10;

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
        }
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
        let diff = diff_text(
            self.history.before(snap.id).unwrap_or(""),
            snap.contents.as_deref().unwrap_or(""),
        );
        Some(CurrentDiff {
            path: path.to_path_buf(),
            id: snap.id,
            kind: snap.kind,
            diff,
        })
    }

    // ---- key handling: one method per action ----

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit(),
            KeyCode::Char('q') | KeyCode::Esc => self.quit(),
            KeyCode::Down => self.select_next(),
            KeyCode::Up => self.select_prev(),
            KeyCode::Left if shift => self.playhead_back(JUMP),
            KeyCode::Right if shift => self.playhead_forward(JUMP),
            KeyCode::Left => self.playhead_back(1),
            KeyCode::Right => self.playhead_forward(1),
            KeyCode::Char('H') => self.playhead_back(JUMP),
            KeyCode::Char('L') => self.playhead_forward(JUMP),
            KeyCode::Home => self.set_playhead(0),
            KeyCode::End => self.set_playhead(usize::MAX), // clamped to the newest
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

    pub fn playhead_back(&mut self, n: usize) {
        self.set_playhead(self.playhead.saturating_sub(n));
    }

    pub fn playhead_forward(&mut self, n: usize) {
        self.set_playhead(self.playhead.saturating_add(n));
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
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.playhead, 24);
        app.handle_key(key(KeyCode::Home));
        assert_eq!(app.playhead, 0);
        app.handle_key(key(KeyCode::Char('L')));
        assert_eq!(app.playhead, 10);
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
        app.history.record(Path::new("d.txt"), Some("x".into()));
        assert_eq!(app.playhead, 1);
        assert_eq!(app.newer_count(), 2);
    }
}
