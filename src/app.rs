// All the program's screen state lives in `App`. The UI code (ui.rs) only
// reads it; key presses and new snapshots are the only things that change it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::diff::{FileDiff, diff_text};
use crate::snapshot::{ChangeKind, History};

pub struct App {
    pub history: History,
    pub selected: usize, // row in the file list (0 = most recently changed)
    pub scroll: u16,     // how many diff lines are scrolled off the top
    pub should_quit: bool,
    pub root: PathBuf,
}

// One row of the file list.
pub struct FileEntry {
    pub path: PathBuf,
    pub added: usize, // totals for this session, compared with the baseline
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
        App {
            history,
            selected: 0,
            scroll: 0,
            should_quit: false,
            root,
        }
    }

    // Files that have snapshots, newest change first, with the id of each
    // file's newest snapshot. The `&Path`s borrow from `self.history`.
    fn recent(&self) -> Vec<(&Path, usize)> {
        let mut seen: HashSet<&Path> = HashSet::new();
        let mut out = Vec::new();
        for snap in self.history.snapshots.iter().rev() {
            // `insert` returns true only the first (= newest) time.
            if seen.insert(snap.path.as_path()) {
                out.push((snap.path.as_path(), snap.id));
            }
        }
        out
    }

    // The file list, with totals. Recomputed on demand; the UI calls this
    // every frame (immediate mode), which is fine for small projects.
    pub fn files(&self) -> Vec<FileEntry> {
        self.recent()
            .into_iter()
            .map(|(path, _)| {
                let d = diff_text(
                    self.history.baseline_of(path).unwrap_or(""),
                    self.history.current_of(path).unwrap_or(""),
                );
                FileEntry {
                    path: path.to_path_buf(),
                    added: d.added,
                    removed: d.removed,
                }
            })
            .collect()
    }

    // The selected file's newest snapshot, diffed against what came before.
    pub fn current_diff(&self) -> Option<CurrentDiff> {
        let recent = self.recent();
        let (path, id) = *recent.get(self.selected)?;
        let snap = self.history.get(id)?;
        let diff = diff_text(
            self.history.before(id).unwrap_or(""),
            snap.contents.as_deref().unwrap_or(""),
        );
        Some(CurrentDiff {
            path: path.to_path_buf(),
            id,
            kind: snap.kind,
            diff,
        })
    }

    // ---- key handling: one method per action ----

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit(),
            KeyCode::Char('q') | KeyCode::Esc => self.quit(),
            KeyCode::Down => self.select_next(),
            KeyCode::Up => self.select_prev(),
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
        let count = self.recent().len();
        if count > 0 && self.selected + 1 < count {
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

    // ---- keeping the selection steady while new snapshots arrive ----
    // The list is sorted newest-first, so new changes shuffle the rows. Without
    // this, the highlight would jump to a different file under your cursor.

    // Remember what is selected (path and its newest snapshot id).
    pub fn selection_key(&self) -> Option<(PathBuf, usize)> {
        self.recent()
            .get(self.selected)
            .map(|(p, id)| (p.to_path_buf(), *id))
    }

    // Call after new snapshots were recorded. If the top row was selected we
    // keep following the newest change; otherwise we stay on the same file.
    pub fn restore_selection(&mut self, before: Option<(PathBuf, usize)>) {
        let Some((path, id)) = before.clone() else {
            self.selected = 0;
            self.scroll = 0;
            return;
        };
        if self.selected != 0 {
            let position = self.recent().iter().position(|(p, _)| *p == path.as_path());
            if let Some(i) = position {
                self.selected = i;
            }
        }
        let count = self.recent().len();
        self.selected = self.selected.min(count.saturating_sub(1));
        if self.selection_key() != Some((path, id)) {
            self.scroll = 0; // the diff on screen is different now
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn app_with_files() -> App {
        let mut h = History::new();
        for name in ["a.txt", "b.txt", "c.txt"] {
            let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
            h.record(Path::new(name), Some(text));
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
    fn selection_with_no_files_is_safe() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!((app.selected, app.scroll), (0, 0));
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
    fn selection_follows_file_not_row() {
        let mut app = app_with_files(); // rows: c, b, a
        app.handle_key(key(KeyCode::Down)); // select b
        let before = app.selection_key();
        app.history.record(Path::new("a.txt"), Some("new\n".into())); // a jumps to top
        app.restore_selection(before);
        assert_eq!(app.selection_key().unwrap().0, PathBuf::from("b.txt"));
    }
}
