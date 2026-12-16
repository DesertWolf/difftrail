// Drawing. `draw` is called once per frame and rebuilds the whole screen from
// scratch ("immediate mode"): there are no widgets to update, we just describe
// what the screen should look like right now. Because it only needs to read,
// it takes `&App` (a shared borrow). Only app.rs and main.rs hold `&mut App`,
// so it's impossible for drawing to change state by accident.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};

use crate::app::{App, FileEntry};
use crate::diff::{DiffLine, LineKind, hunk_header};
use crate::snapshot::ChangeKind;
use crate::timeline::timeline_ticks;

const GREEN: Style = Style::new().fg(Color::Green);
const YELLOW: Style = Style::new().fg(Color::Yellow);
const RED: Style = Style::new().fg(Color::Red);
const CYAN: Style = Style::new().fg(Color::Cyan);
const DIM: Style = Style::new().add_modifier(Modifier::DIM);

pub fn draw(frame: &mut Frame, app: &App) {
    // A Layout cuts a Rect (a rectangle of screen) into pieces using
    // constraints: Length = exactly N rows/cols, Min = at least N and takes
    // the rest, Percentage = a share of the space.
    let [main, timeline, status] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)]).areas(main);

    let files = app.files();
    draw_file_list(frame, left, app, &files);
    draw_diff(frame, right, app);
    draw_timeline(frame, timeline, app);
    draw_status(frame, status, app);
}

// Two lines: a row of ticks, then "where am I" text and the "N new" badge.
fn draw_timeline(frame: &mut Frame, area: Rect, app: &App) {
    let [ticks_row, info_row] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);

    // Line 1: one coloured tick per snapshot (or bucket), blank for gaps.
    // `timeline_ticks` does the maths; we only turn its answer into Spans.
    let ticks = timeline_ticks(
        &app.history.snapshots,
        app.playhead,
        ticks_row.width as usize,
    );
    let spans: Vec<Span> = ticks
        .iter()
        .map(|t| match t.kind {
            None => Span::raw(" "),
            Some(kind) => {
                let color = match kind {
                    ChangeKind::Created => GREEN,
                    ChangeKind::Modified => YELLOW,
                    ChangeKind::Deleted => RED,
                };
                if t.is_playhead {
                    // Reversed colours + a heavier glyph make the playhead pop.
                    Span::styled("┃", color.add_modifier(Modifier::REVERSED))
                } else {
                    Span::styled("│", color)
                }
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(Line::from(spans)), ticks_row);

    // Line 2: left = position, right = badge. Two paragraphs on the same row.
    let left = match app.playhead_snapshot() {
        Some(snap) => format!(
            "#{}/{} · {} · {}",
            snap.id,
            app.history.snapshots.len(),
            snap.time.format("%H:%M:%S"),
            snap.path.display()
        ),
        None => "no snapshots yet".to_string(),
    };
    frame.render_widget(Paragraph::new(left), info_row);
    let newer = app.newer_count();
    let badge = if app.live {
        Span::styled("▶ LIVE", GREEN)
    } else if newer > 0 {
        Span::styled(format!("⏸ PAUSED · {newer} new →"), YELLOW)
    } else {
        Span::styled("⏸ PAUSED", YELLOW)
    };
    frame.render_widget(Paragraph::new(badge).alignment(Alignment::Right), info_row);
}

fn draw_file_list(frame: &mut Frame, area: Rect, app: &App, files: &[FileEntry]) {
    let block = Block::bordered().title(" Changed files ");
    // Inside the border, minus 2 columns for the highlight marker "> ".
    let inner_width = area.width.saturating_sub(2 + 2) as usize;

    let items: Vec<ListItem> = files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            // Build the row as a `Line` made of colored `Span`s.
            let dot = if i == 0 { "● " } else { "  " };
            let counts = format!(" +{} -{}", f.added, f.removed);
            let room = inner_width.saturating_sub(dot.chars().count() + counts.chars().count());
            let name = shorten(&f.path.display().to_string(), room);
            ListItem::new(Line::from(vec![
                Span::styled(dot, GREEN),
                Span::raw(name),
                Span::styled(format!(" +{}", f.added), GREEN),
                Span::styled(format!(" -{}", f.removed), RED),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol("> ")
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    // A ListState remembers which row is highlighted. We make a fresh one each
    // frame from App's `selected`, so App stays the single source of truth.
    let mut state = ListState::default().with_selected(if files.is_empty() {
        None
    } else {
        Some(app.selected)
    });
    frame.render_stateful_widget(list, area, &mut state);
}

// Cut a long path from the left, keeping the end (the file name matters most).
fn shorten(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let tail: String = text.chars().skip(count - keep).collect();
    format!("…{tail}")
}

fn draw_diff(frame: &mut Frame, area: Rect, app: &App) {
    let Some(current) = app.current_diff() else {
        // Empty state: a one-line message in the vertical middle.
        let message = if app.baseline_done {
            "Waiting for changes…".to_string()
        } else {
            format!("Loading baseline… {} files", app.baseline_files)
        };
        let block = Block::bordered().title(" Diff ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let middle = Rect::new(
            inner.x,
            inner.y + inner.height / 2,
            inner.width,
            1.min(inner.height),
        );
        frame.render_widget(
            Paragraph::new(message)
                .alignment(Alignment::Center)
                .style(DIM),
            middle,
        );
        return;
    };

    let title = format!(
        " {} · snapshot #{} · {} ",
        current.path.display(),
        current.id,
        current.kind.label()
    );

    // Turn our DiffLines into ratatui Lines. We build every line, then
    // `.scroll()` hides the first `app.scroll` of them.
    let mut lines: Vec<Line> = Vec::new();
    for hunk in &current.diff.hunks {
        lines.push(Line::from(Span::styled(hunk_header(hunk), CYAN)));
        for l in hunk {
            lines.push(diff_line(l));
        }
    }

    let paragraph = Paragraph::new(lines)
        .block(Block::bordered().title(title))
        .scroll((app.scroll, 0));
    frame.render_widget(paragraph, area);
}

// One DiffLine -> a gutter (old and new line numbers) + the colored text.
fn diff_line(l: &DiffLine) -> Line<'static> {
    let num = |n: Option<usize>| match n {
        Some(n) => format!("{n:>4}"),
        None => "    ".to_string(), // `None`: this side has no such line
    };
    let (style, prefix) = match l.kind {
        LineKind::Added => (GREEN, '+'),
        LineKind::Removed => (RED, '-'),
        LineKind::Context => (DIM, ' '),
    };
    // Tabs would confuse the screen buffer, so show them as spaces.
    let text = l.text.replace('\t', "    ");
    Line::from(vec![
        Span::styled(format!("{} {} │", num(l.old_no), num(l.new_no)), DIM),
        Span::styled(format!("{prefix}{text}"), style),
    ])
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    // A recent notice replaces the normal status text: errors in red, others dim.
    if let Some(n) = &app.notice {
        let (prefix, style) = if n.is_error {
            ("error: ", RED)
        } else {
            ("", DIM)
        };
        frame.render_widget(
            Paragraph::new(format!("{prefix}{}", n.text))
                .style(style.add_modifier(Modifier::REVERSED)),
            area,
        );
        return;
    }
    let text = format!(
        "watching {} · {} snapshots · ↑↓ file  ←→ time  L live  j/k scroll  q quit",
        app.root.display(),
        app.history.snapshots.len()
    );
    frame.render_widget(
        Paragraph::new(text).style(Style::new().add_modifier(Modifier::REVERSED)),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::History;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::{Path, PathBuf};

    // Render into an in-memory screen and read it back as plain text.
    fn render(app: &App, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_two_panes_and_status() {
        let mut h = History::new();
        h.set_baseline(PathBuf::from("src/a.txt"), "one\ntwo\nthree\n".into());
        h.record(
            Path::new("src/a.txt"),
            Some("one\nTWO\nthree\nfour\n".into()),
        );
        h.record(Path::new("b.txt"), Some("hello\nworld\n".into()));
        let app = App::new(PathBuf::from("/proj"), h);

        let screen = render(&app, 80, 20);
        println!("{screen}");

        assert!(screen.contains("Changed files"));
        assert!(screen.contains("● b.txt +2 -0"));
        assert!(screen.contains("src/a.txt +2 -1"));
        assert!(screen.contains("b.txt · snapshot #2 · created"));
        assert!(screen.contains("+hello"));
        assert!(screen.contains("@@ -0,0 +1,2 @@"));
        assert!(screen.contains(
            "watching /proj · 2 snapshots · ↑↓ file  ←→ time  L live  j/k scroll  q quit"
        ));
    }

    #[test]
    fn renders_live_badge_and_loading_state() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(crate::watcher::WatchMsg::BaselineFile(
            "a".into(),
            "x".into(),
        ));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("Loading baseline… 1 files"));
        app.apply(crate::watcher::WatchMsg::BaselineDone(1));
        app.apply(crate::watcher::WatchMsg::Changed(
            "a".into(),
            Some("y".into()),
        ));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("▶ LIVE"));
        assert!(!screen.contains("Loading"));
    }

    #[test]
    fn renders_error_and_skip_in_status_bar() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(crate::watcher::WatchMsg::Error("disk on fire".into()));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("error: disk on fire"));
        app.apply(crate::watcher::WatchMsg::Skipped("pic.png".into()));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("skipped binary/large: pic.png"));
    }

    #[test]
    fn renders_empty_state() {
        let app = App::new(PathBuf::from("/proj"), History::new());
        let screen = render(&app, 80, 20);
        assert!(screen.contains("Waiting for changes…"));
        assert!(screen.contains("0 snapshots"));
    }

    // Fake session: 6 snapshots over 3 files, with a pause before #4 and #6.
    fn fake_app() -> App {
        use chrono::{Local, TimeZone};
        let mut h = History::new();
        h.set_baseline(PathBuf::from("src/a.txt"), "one\ntwo\nthree\n".into());
        let rec = |h: &mut History, path: &str, text: Option<&str>| {
            h.record(Path::new(path), text.map(String::from));
        };
        rec(&mut h, "src/a.txt", Some("one\nTWO\nthree\n")); // 1 modified
        rec(&mut h, "notes.md", Some("# Notes\n")); // 2 created
        rec(&mut h, "src/a.txt", Some("one\nTWO\nthree\nfour\n")); // 3 modified
        rec(&mut h, "src/b.rs", Some("fn main() {}\n")); // 4 created
        rec(&mut h, "notes.md", Some("# Notes\n- todo\n")); // 5 modified
        rec(&mut h, "src/b.rs", None); // 6 deleted
        // Give them fixed, spread-out times so the output is predictable.
        let secs = [0, 1, 2, 10, 11, 20];
        for (snap, s) in h.snapshots.iter_mut().zip(secs) {
            snap.time = Local.with_ymd_and_hms(2026, 12, 15, 22, 15, 19).unwrap()
                + chrono::TimeDelta::seconds(s);
        }
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.set_playhead(2); // snapshot #3
        app.live = false; // we stepped back in time
        app
    }

    #[test]
    fn renders_timeline_with_playhead_at_3() {
        let app = fake_app();
        let screen = render(&app, 100, 24);
        println!("{screen}");

        // Only files changed up to #3, with totals as of #3; ● on #3's file.
        assert!(screen.contains("● src/a.txt +2 -1"));
        assert!(screen.contains("notes.md +1 -0"));
        assert!(!screen.contains("b.rs +"));
        // Diff pane shows snapshot #3 against #1.
        assert!(screen.contains("src/a.txt · snapshot #3 · modified"));
        assert!(screen.contains("+four"));
        // Timeline: ticks (blank gaps before #4 and #6), info line, badge.
        assert!(screen.contains("││┃ ││ │"), "ticks with gaps:\n{screen}");
        assert!(screen.contains("#3/6 · 22:15:21 · src/a.txt"));
        assert!(screen.contains("⏸ PAUSED · 3 new →"));
    }
}
