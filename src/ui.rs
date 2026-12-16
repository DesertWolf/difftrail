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

const GREEN: Style = Style::new().fg(Color::Green);
const RED: Style = Style::new().fg(Color::Red);
const CYAN: Style = Style::new().fg(Color::Cyan);
const DIM: Style = Style::new().add_modifier(Modifier::DIM);

pub fn draw(frame: &mut Frame, app: &App) {
    // A Layout cuts a Rect (a rectangle of screen) into pieces using
    // constraints: Length = exactly N rows/cols, Min = at least N and takes
    // the rest, Percentage = a share of the space.
    let [main, status] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)]).areas(main);

    let files = app.files();
    draw_file_list(frame, left, app, &files);
    draw_diff(frame, right, app);
    draw_status(frame, status, app);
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
            Paragraph::new("Waiting for changes…")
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
    let text = format!(
        "watching {} · {} snapshots · ↑↓ select  j/k scroll  q quit",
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
        assert!(screen.contains("watching /proj · 2 snapshots · ↑↓ select  j/k scroll  q quit"));
    }

    #[test]
    fn renders_empty_state() {
        let app = App::new(PathBuf::from("/proj"), History::new());
        let screen = render(&app, 80, 20);
        assert!(screen.contains("Waiting for changes…"));
        assert!(screen.contains("0 snapshots"));
    }
}
