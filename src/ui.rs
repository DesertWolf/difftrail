// Drawing. `draw` is called once per frame and rebuilds the whole screen from
// scratch ("immediate mode"): there are no widgets to update, we just describe
// what the screen should look like right now. Because it only needs to read,
// it takes `&App` (a shared borrow). Only app.rs and main.rs hold `&mut App`,
// so it's impossible for drawing to change state by accident.
//
// Glyph rule: only single-width characters. No emoji (they are drawn two
// cells wide in many terminals, which shifts everything after them). The
// non-ASCII characters we use are listed in `tests::only_single_width_glyphs`.

use std::path::Path;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};

use crate::app::{App, CompareMode, FileEntry, PendingRestore, PendingRewind};
use crate::diff::{DiffLine, LineKind, hunk_header};
use crate::plural;
use crate::restore::Change;
use crate::snapshot::ChangeKind;
use crate::timeline::timeline_ticks;

const GREEN: Style = Style::new().fg(Color::Green);
const YELLOW: Style = Style::new().fg(Color::Yellow);
const RED: Style = Style::new().fg(Color::Red);
const CYAN: Style = Style::new().fg(Color::Cyan);
const MAGENTA: Style = Style::new().fg(Color::Magenta);
const DIM: Style = Style::new().add_modifier(Modifier::DIM);

// Breakpoints: how wide the terminal must be for each layout.
const WIDE_MIN: u16 = 100; // file list takes 30% of the width
const MEDIUM_MIN: u16 = 70; // file list is a fixed 24 columns
const MEDIUM_LIST_WIDTH: u16 = 24;
const OVERLAY_WIDTH: u16 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Wide,   // file list 30% | diff 70%
    Medium, // file list 24 columns | diff
    Narrow, // diff only; Tab shows the file list on top of it
}

// The layout is chosen from the terminal's width alone. Because we redraw the
// whole screen every frame, a resize just means the next frame picks again.
pub fn layout_mode(width: u16) -> LayoutMode {
    if width >= WIDE_MIN {
        LayoutMode::Wide
    } else if width >= MEDIUM_MIN {
        LayoutMode::Medium
    } else {
        LayoutMode::Narrow
    }
}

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

    let mode = layout_mode(frame.area().width);
    let files = app.files();
    match mode {
        LayoutMode::Wide | LayoutMode::Medium => {
            let widths = if mode == LayoutMode::Wide {
                [Constraint::Percentage(30), Constraint::Percentage(70)]
            } else {
                [Constraint::Length(MEDIUM_LIST_WIDTH), Constraint::Min(0)]
            };
            let [left, right] = Layout::horizontal(widths).areas(main);
            draw_file_list(frame, left, app, &files);
            draw_diff(frame, right, app);
        }
        LayoutMode::Narrow => {
            draw_diff(frame, main, app);
            if app.show_files {
                // An overlay: clear a strip on the left, then draw the list
                // in it. Widgets drawn later paint over earlier ones.
                let strip = Rect::new(main.x, main.y, OVERLAY_WIDTH.min(main.width), main.height);
                frame.render_widget(Clear, strip);
                draw_file_list(frame, strip, app, &files);
            }
        }
    }
    draw_timeline(frame, timeline, app);
    draw_status(frame, status, app, mode);
    if app.show_help {
        draw_help(frame, frame.area(), app);
    }
    if let Some(pending) = &app.pending_restore {
        draw_restore_confirm(frame, frame.area(), app, pending);
    }
    if let Some(pending) = &app.pending_rewind {
        draw_rewind_confirm(frame, frame.area(), app, pending);
    }
}

// Two lines: a row of ticks, then "where am I" text and the live/paused badge.
fn draw_timeline(frame: &mut Frame, area: Rect, app: &App) {
    let [ticks_row, info_row] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);

    // Line 1: one coloured tick per snapshot (or bucket), blank for gaps.
    // `timeline_ticks` does the maths; we only turn its answer into Spans.
    let turn = app.playhead_turn();
    let ticks = timeline_ticks(
        &app.history.snapshots,
        app.playhead,
        ticks_row.width as usize,
        app.turn_gap,
        turn.map(|t| (t.first, t.last)),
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
                // A restore (`r`) gets its own colour, whatever the kind.
                let color = if t.restored { MAGENTA } else { color };
                // The playhead's turn is underlined; the playhead itself is
                // reversed (colours swapped) with a heavier glyph.
                let color = if t.in_turn {
                    color.add_modifier(Modifier::UNDERLINED)
                } else {
                    color
                };
                // Changes made while difftrail was closed are drawn dim.
                let color = if t.offline {
                    color.add_modifier(Modifier::DIM)
                } else {
                    color
                };
                if t.is_playhead {
                    Span::styled("┃", color.add_modifier(Modifier::REVERSED))
                } else {
                    Span::styled("│", color)
                }
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(Line::from(spans)), ticks_row);

    // Line 2: right = badge, left = position. The badge is decided first so
    // the left text can be shortened to leave room for it.
    let newer = app.newer_count();
    let (badge_text, badge_style) = if app.live {
        // "… editing": the newest turn is still in progress.
        let text = if app.is_editing() {
            "● LIVE … editing"
        } else {
            "● LIVE"
        };
        (text.to_string(), GREEN)
    } else if newer > 0 {
        (format!("‖ PAUSED · {newer} new →"), YELLOW)
    } else {
        ("‖ PAUSED".to_string(), YELLOW)
    };
    let room = (info_row.width as usize).saturating_sub(badge_text.chars().count() + 2);
    // "turn 3/5 · 4 files · +23 -7" for the playhead's turn so far.
    let turn_info = match (app.turn_position(), app.turn_summary()) {
        (Some((n, total)), Some(summary)) => Some(format!(
            "turn {n}/{total} · {} · +{} -{}",
            plural::count(summary.files.len(), "file"),
            summary.added,
            summary.removed
        )),
        _ => None,
    };
    let left = match app.playhead_snapshot() {
        Some(snap) => position_text(
            snap.id,
            app.history.snapshots.len(),
            &snap.time.format("%H:%M:%S").to_string(),
            turn_info.as_deref(),
            &snap.path.display().to_string(),
            room,
        ),
        None => "no snapshots yet".to_string(),
    };
    frame.render_widget(Paragraph::new(left), info_row);
    frame.render_widget(
        Paragraph::new(Span::styled(badge_text, badge_style)).alignment(Alignment::Right),
        info_row,
    );
}

// "#3/6 · 22:15:21 · turn 2/3 · 4 files · +23 -7 · src/a.txt". When there is
// not enough `room` we give things up in order: first the path is shortened
// (down to 12 columns), then it is dropped, then the time, then the turn info.
pub fn position_text(
    id: usize,
    total: usize,
    time: &str,
    turn: Option<&str>,
    path: &str,
    room: usize,
) -> String {
    let at = format!("#{id}/{total}");
    let fits = |text: &str| text.chars().count() <= room;
    // Pieces joined with " · "; empty ones are left out.
    let join = |parts: &[&str]| {
        parts
            .iter()
            .filter(|p| !p.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let turn = turn.unwrap_or("");

    // 1. Everything, with the path shortened to what is left (at least 12).
    let without_path = join(&[&at, time, turn]);
    let path_room = room.saturating_sub(without_path.chars().count() + 3);
    if path_room >= 12 {
        return format!("{without_path} · {}", shorten_path(path, path_room));
    }
    // 2..4. Drop the path, then the time, then the turn info.
    for candidate in [
        without_path,
        join(&[&at, turn]),
        join(&[&at, time]),
        at.clone(),
    ] {
        if fits(&candidate) {
            return candidate;
        }
    }
    at
}

fn draw_file_list(frame: &mut Frame, area: Rect, app: &App, files: &[FileEntry]) {
    // The title counts reviewed files: " Changed files 2/5 ✓ ", or just
    // " Files 2/5 ✓ " when the list is narrow.
    let (done, total) = app.review_counts();
    let long = format!(" Changed files {done}/{total} ✓ ");
    let title = if files.is_empty() {
        " Changed files ".to_string()
    } else if long.chars().count() + 2 <= area.width as usize {
        long
    } else {
        format!(" Files {done}/{total} ✓ ")
    };
    let block = Block::bordered().title(title);
    // Inside the border, minus 1 column for the highlight marker ">".
    let inner_width = area.width.saturating_sub(2 + 1) as usize;

    let items: Vec<ListItem> = files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            // Build the row as a `Line` made of colored `Span`s.
            // ● = the file of the snapshot under the playhead. ◦ (dim) = it was
            // already different from the baseline at launch: not this session.
            // ✓ = this version of the file is marked as reviewed (`m`); it
            // takes the place of the other two.
            let (dot, dot_style) = if app.is_reviewed(&f.path) {
                ("✓", GREEN)
            } else if f.pre_existing {
                ("◦", DIM)
            } else if i == 0 {
                ("●", GREEN)
            } else {
                (" ", GREEN)
            };
            // A red `!` right after it (and a red name) = a risky change.
            // Dismissed with `d`: a dim `!` and a normal name.
            let (flag, flag_style, name_style) = if f.risks.is_empty() {
                (" ", Style::new(), Style::new())
            } else if app.flags_dismissed(&f.path) {
                ("!", DIM, Style::new())
            } else {
                let red = RED.add_modifier(Modifier::BOLD);
                ("!", red, red)
            };
            let counts = format!(" +{} -{}", f.added, f.removed);
            let room = inner_width.saturating_sub(2 + counts.chars().count());
            let name = shorten_path(&f.path.display().to_string(), room);
            ListItem::new(Line::from(vec![
                Span::styled(dot, dot_style),
                Span::styled(flag, flag_style),
                Span::styled(name, name_style),
                Span::styled(format!(" +{}", f.added), GREEN),
                Span::styled(format!(" -{}", f.removed), RED),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol(">")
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

// Shorten a path to at most `max` columns by dropping folders from the LEFT,
// so the file name stays whole: `src/deep/snapshot.rs` -> `…/deep/snapshot.rs`
// -> `…/snapshot.rs`. Only if even `…/name` is too long is the name itself cut.
pub fn shorten_path(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    // Windows paths use `\` between folders; everywhere else it's `/`.
    let sep = if cfg!(windows) && path.contains('\\') {
        "\\"
    } else {
        "/"
    };
    let parts: Vec<&str> = path.split(sep).collect();
    let n = parts.len();
    // Try keeping the last k parts, starting with the most (k = n - 1).
    // `parts[n - k..]` is a slice: the last k items.
    for k in (1..n).rev() {
        let candidate = format!("…{sep}{}", parts[n - k..].join(sep));
        if candidate.chars().count() <= max {
            return candidate;
        }
    }
    // Nothing fits with its folder marker: cut the file name from the left.
    let keep = max.saturating_sub(1);
    let count = path.chars().count();
    let tail: String = path.chars().skip(count.saturating_sub(keep)).collect();
    if max == 0 {
        String::new()
    } else {
        format!("…{tail}")
    }
}

fn draw_diff(frame: &mut Frame, area: Rect, app: &App) {
    let Some(current) = app.current_diff() else {
        // Empty state: a one-line message in the vertical middle.
        let message = if app.baseline_done {
            "Waiting for changes…".to_string()
        } else if app.head_files > 0 {
            format!(
                "Loading baseline… {} from HEAD",
                plural::count(app.head_files, "file")
            )
        } else {
            format!(
                "Loading baseline… {}",
                plural::count(app.baseline_files, "file")
            )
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

    // Title: `path · snapshot #id · kind [mode]`, with the path shortened to
    // whatever room the pane has.
    let mode_tag = match (current.mode, current.turn) {
        (CompareMode::Step, _) => "[step]".to_string(),
        (CompareMode::Session, _) => "[session]".to_string(),
        (CompareMode::Turn, Some((n, total))) => format!("[turn {n}/{total}]"),
        (CompareMode::Turn, None) => "[turn]".to_string(),
    };
    let what = match current.id {
        Some(id) => format!("snapshot #{id}"),
        None => "before launch".to_string(), // a pre-existing change
    };
    // A change found when a saved session was reopened says so.
    let closed = if current.offline {
        " · while closed"
    } else {
        ""
    };
    let reviewed = if app.is_reviewed(&current.path) {
        " · ✓ reviewed"
    } else {
        ""
    };
    let restored = match current.restored_from {
        // id 0 means the launch version, which has no snapshot of its own.
        Some(0) => " · restored from start".to_string(),
        Some(id) => format!(" · restored from #{id}"),
        None => String::new(),
    };
    let rest = format!(
        " · {what}{closed} · {} {mode_tag}{reviewed}{restored} ",
        current.kind.label()
    );
    let path_room = (area.width as usize).saturating_sub(2 + 1 + rest.chars().count());
    let title = format!(
        " {}{rest}",
        shorten_path(&current.path.display().to_string(), path_room.max(8))
    );

    // Turn our DiffLines into ratatui Lines. We build every line, then
    // `.scroll()` hides the first `app.scroll` of them.
    let mut lines: Vec<Line> = Vec::new();
    // Risk flags first, one per line, so they are the first thing you read.
    // Dismissed ones stay visible, dimmed, so you still know why.
    let dismissed = app.flags_dismissed(&current.path);
    for risk in &current.risks {
        let (text, style) = if dismissed {
            (format!("! {} (dismissed)", risk.describe()), DIM)
        } else {
            (
                format!("! {}", risk.describe()),
                RED.add_modifier(Modifier::BOLD),
            )
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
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

// The key hints, as (priority, text) in the order they are shown. When space
// runs short the hints with the biggest priority number are dropped first.
const HINTS: &[(u8, &str)] = &[
    (4, "↑↓ file"),
    (3, "←→ time"),
    (5, "L live"),
    (6, "[ ] turn"),
    (7, "v mode"),
    (6, "m reviewed"),
    (8, "j/k scroll"),
    (9, "Tab files"),
    (2, "? help"),
    (1, "q quit"),
];
const HINT_SEPARATOR: &str = "  ";

// Build the status line for `width` columns. It is made of whole pieces only
// (never a half-cut word) and is never longer than `width`. When space runs
// short we give things up in this order, one step at a time, until it fits:
// the least important hints, then the full folder path (shown as just the
// folder name, then dropped), then more hints. `q quit` and `? help` last.
// The first number is which left-hand text to use, the second is the hint
// cutoff (hints with a priority number above it are hidden).
const STEPS: &[(usize, u8)] = &[
    (0, 9),
    (0, 8),
    (0, 7),
    (0, 6),
    (0, 5),
    (1, 5),
    (1, 4),
    (2, 4),
    (2, 3),
    (3, 3),
    (3, 2),
    (4, 2),
];

// `narrow`: the file list is hidden and Tab is the only way to show it, so in
// that layout the Tab hint is important. In the others it does nothing, so
// it isn't shown at all.
pub fn status_line(
    root: &Path,
    snapshots: usize,
    baseline: &str,
    width: usize,
    narrow: bool,
) -> String {
    let full = root.display().to_string();
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| full.clone());
    let snaps = plural::count(snapshots, "snapshot");
    let lefts = [
        format!("watching {full} · {snaps} · baseline {baseline}"),
        format!("watching {name} · {snaps} · baseline {baseline}"),
        format!("{snaps} · baseline {baseline}"),
        snaps.clone(),
        String::new(),
    ];

    // `cutoff` keeps the hints whose priority number is <= cutoff.
    let hints_for = |cutoff: u8| -> String {
        HINTS
            .iter()
            .filter_map(|(priority, text)| {
                let is_tab = text.starts_with("Tab");
                if is_tab && !narrow {
                    return None;
                }
                let priority = if is_tab { 3 } else { *priority };
                (priority <= cutoff).then_some(*text)
            })
            .collect::<Vec<_>>()
            .join(HINT_SEPARATOR)
    };
    let fits = |text: &str| text.chars().count() <= width;

    for &(left, cutoff) in STEPS {
        let (left, hints) = (&lefts[left], hints_for(cutoff));
        let line = if left.is_empty() {
            hints
        } else {
            format!("{left} · {hints}")
        };
        if fits(&line) {
            return line;
        }
    }
    // Hints only, as many as fit; then bare `q quit`; then nothing.
    for cutoff in (1..=9).rev() {
        let hints = hints_for(cutoff);
        if fits(&hints) {
            return hints;
        }
    }
    String::new()
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App, mode: LayoutMode) {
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
    let text = status_line(
        &app.root,
        app.history.snapshots.len(),
        &app.history.baseline_label(),
        area.width as usize,
        mode == LayoutMode::Narrow,
    );
    frame.render_widget(
        Paragraph::new(text).style(Style::new().add_modifier(Modifier::REVERSED)),
        area,
    );
}

// Every key, for the `?` popup.
const HELP: &[(&str, &str)] = &[
    ("↑ ↓", "select a file"),
    ("← →", "step back / forward in time"),
    ("Shift+← →  H", "jump 10 snapshots back / forward"),
    ("Home", "first snapshot (pauses live)"),
    ("End  L", "newest snapshot, back to live"),
    (
        "j  k  g",
        "scroll the diff down / up / to the top (PgDn PgUp: by 10)",
    ),
    ("[  ]", "previous / next turn (its last snapshot)"),
    ("v", "compare mode: step, turn, session"),
    ("m  M", "mark file / whole turn reviewed (✓)"),
    ("n  !", "next unreviewed / flagged (!) file"),
    (
        "d  r",
        "dismiss this file's flags / restore it to the playhead",
    ),
    ("R", "rewind every file to the playhead"),
    ("Tab", "show / hide the file list (narrow)"),
    ("?", "this help"),
    ("q  Esc  Ctrl+C", "quit"),
];

// What the baseline is (the status bar shows which one is in use).
const BASELINE_HELP: &[&str] = &[
    "Baseline: what session mode compares with",
    "  HEAD a1b2c3d  the last git commit, read once at launch",
    "  start         the files as they were when difftrail started",
    "  ◦ marks changes that were already there at launch.",
    "  A commit made during the session is not picked up (TODO).",
];

// One line about saved history, for the help popup.
fn saved_help(app: &App) -> String {
    match &app.saved {
        Some(saved) => format!(
            "Saved in .difftrail/: {} of {} (--max-history-mb); opens as it was",
            format_size(saved.size()),
            format_size(saved.cap_bytes)
        ),
        None => "Not saved (--no-save): history ends when difftrail quits".to_string(),
    }
}

// 1234 -> "1.2 KB". Decimal units (1 KB = 1000 bytes), like most file managers.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes == u64::MAX {
        return "no limit".to_string();
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn draw_help(frame: &mut Frame, area: Rect, app: &App) {
    let key_width = HELP
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = HELP
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(format!("{key:<key_width$}"), CYAN),
                Span::raw(format!("  {what}")),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    for (i, text) in BASELINE_HELP.iter().enumerate() {
        let style = if i == 0 { CYAN } else { Style::new() };
        lines.push(Line::from(Span::styled(*text, style)));
    }
    // Where history is kept, and how much room it takes.
    lines.push(Line::from(Span::raw(saved_help(app))));

    // Centre a box that fits its text, but never bigger than the screen.
    let want_w = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 4;
    let want_h = lines.len() as u16 + 2;
    let w = want_w.min(area.width);
    let h = want_h.min(area.height);
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(" Help ")
                // On the bottom border so it can't be cut off on short screens.
                .title_bottom(" press any key to close "),
        ),
        popup,
    );
}

// The confirmation popup for `r` (restore), drawn like `draw_help`: cleared
// and centered, sized to fit its own (usually short) text.
fn draw_restore_confirm(frame: &mut Frame, area: Rect, app: &App, pending: &PendingRestore) {
    // id 0 is the launch version, which has no snapshot (and so no time) of
    // its own; see the comment on `PendingRestore::from_id`.
    let restore_line = if pending.from_id == 0 {
        "restore to launch version".to_string()
    } else {
        let time = app
            .history
            .get(pending.from_id)
            .map(|s| s.time.format("%H:%M:%S").to_string())
            .unwrap_or_default();
        format!("restore to #{} ({time})", pending.from_id)
    };
    let mut lines = vec![
        Line::from(pending.path.display().to_string()),
        Line::from(restore_line),
        Line::from(pending.what.clone()),
    ];
    // The AI may still be mid-edit: warn that it could overwrite this.
    if app.is_editing() {
        lines.push(Line::from(Span::styled(
            "The AI is still editing; it may overwrite this.",
            YELLOW,
        )));
    }

    let title = " Restore ";
    let footer = " y restore · any other key cancels ";
    // The title and the footer sit ON the border line itself (no padding of
    // their own), so they only need 2 extra columns for the border's corners.
    // The content lines get 4 (2 border + 1 padding each side), matching
    // `draw_help`. A short path must not shrink the box below the footer,
    // or "any other key cancels" gets cut off and looks like only `y` works.
    let content_w = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 4;
    let chrome_w = title.chars().count().max(footer.chars().count()) as u16 + 2;
    let want_w = content_w.max(chrome_w);
    let want_h = lines.len() as u16 + 2;
    let w = want_w.min(area.width);
    let h = want_h.min(area.height);
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title).title_bottom(footer)),
        popup,
    );
}

// The confirmation popup for `R` (rewind every file). Like the one for `r`,
// but with one line per file. If the lines don't fit the screen, the list is
// cut short and ends with "... and N more"; the title, the red delete count,
// the AI warning and the footer always stay visible.
fn draw_rewind_confirm(frame: &mut Frame, area: Rect, app: &App, pending: &PendingRewind) {
    let time = app
        .history
        .get(pending.playhead_id)
        .map(|s| s.time.format("%H:%M:%S").to_string())
        .unwrap_or_default();
    let title = format!(
        " Rewind {} to #{} ({time})? ",
        plural::count(pending.files.len(), "file"),
        pending.playhead_id
    );
    let footer = " y rewind · any other key cancels ";

    // The lines that are always there, above and below the file list.
    let deletes = pending
        .files
        .iter()
        .filter(|f| f.change == Change::Delete)
        .count();
    let mut top = Vec::new();
    if deletes > 0 {
        // Deleting is the dangerous part, so it is red and always on screen.
        top.push(Line::from(Span::styled(
            format!("{} will be deleted", plural::count(deletes, "file")),
            RED,
        )));
    }
    let mut bottom = Vec::new();
    // The AI may still be mid-edit: warn that it could overwrite this.
    if app.is_editing() {
        bottom.push(Line::from(Span::styled(
            "The AI is still editing; it may overwrite this.",
            YELLOW,
        )));
    }

    // How many file lines fit: the screen height, minus the 2 border rows
    // and the fixed lines. If they don't all fit, the last row says how many
    // are hidden, so it takes one slot itself.
    let room = (area.height as usize).saturating_sub(2 + top.len() + bottom.len());
    let shown = if pending.files.len() <= room {
        pending.files.len()
    } else {
        room.saturating_sub(1)
    };
    let mut lines = top;
    // Pad the verbs to one width so the paths line up.
    let label_w = pending
        .files
        .iter()
        .map(|f| f.change.label().chars().count())
        .max()
        .unwrap_or(0);
    for file in pending.files.iter().take(shown) {
        let label = file.change.label();
        let style = if file.change == Change::Delete {
            RED
        } else {
            Style::new()
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{label:<label_w$}"), style),
            Span::raw(format!("  {}", file.path.display())),
        ]));
    }
    if shown < pending.files.len() {
        lines.push(Line::from(Span::styled(
            format!("... and {} more", pending.files.len() - shown),
            DIM,
        )));
    }
    lines.extend(bottom);

    // Sized like `draw_restore_confirm`: wide enough for the title, the
    // footer and the longest line, then centered.
    let content_w = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 4;
    let chrome_w = title.chars().count().max(footer.chars().count()) as u16 + 2;
    let w = content_w.max(chrome_w).min(area.width);
    let h = (lines.len() as u16 + 2).min(area.height);
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title).title_bottom(footer)),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::History;
    use crate::watcher::WatchMsg;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    // Fake session: 6 snapshots over 3 files, with a pause before #4 and #6.
    fn fake_app() -> App {
        use chrono::{Local, TimeZone};
        let mut h = History::new();
        h.set_start(PathBuf::from("src/a.txt"), "one\ntwo\nthree\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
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

    // A session with a long path, to see shortening.
    fn deep_app() -> App {
        let mut h = History::new();
        h.record(
            Path::new("src/deeply/nested/folder/snapshot.rs"),
            Some("fn a() {}\n".into()),
        );
        h.record(Path::new("README.md"), Some("# hi\n".into()));
        h.record(
            Path::new("src/deeply/nested/folder/snapshot.rs"),
            Some("fn a() {}\nfn b() {}\n".into()),
        );
        App::new(PathBuf::from("/home/me/projects/rewind"), h)
    }

    #[test]
    fn breakpoints() {
        assert_eq!(layout_mode(140), LayoutMode::Wide);
        assert_eq!(layout_mode(100), LayoutMode::Wide);
        assert_eq!(layout_mode(99), LayoutMode::Medium);
        assert_eq!(layout_mode(70), LayoutMode::Medium);
        assert_eq!(layout_mode(69), LayoutMode::Narrow);
        assert_eq!(layout_mode(1), LayoutMode::Narrow);
    }

    #[test]
    fn shorten_path_keeps_the_file_name_whole() {
        let p = "src/deeply/nested/snapshot.rs";
        assert_eq!(shorten_path(p, 80), p);
        assert_eq!(shorten_path(p, 29), p);
        assert_eq!(shorten_path(p, 28), "…/deeply/nested/snapshot.rs");
        assert_eq!(shorten_path(p, 20), "…/nested/snapshot.rs");
        assert_eq!(shorten_path(p, 19), "…/snapshot.rs");
        assert_eq!(shorten_path(p, 13), "…/snapshot.rs");
        // Only when even `…/name` can't fit does the name itself get cut.
        assert_eq!(shorten_path(p, 12), "…snapshot.rs");
        assert_eq!(shorten_path("a.rs", 3), "…rs");
        assert_eq!(shorten_path(p, 0), "");
        // Never longer than asked, whatever the width.
        for max in 0..40 {
            assert!(shorten_path(p, max).chars().count() <= max);
        }
    }

    #[test]
    fn position_text_degrades_gracefully() {
        let turn = Some("turn 2/5 · 4 files · +23 -7");
        let all = position_text(3, 6, "22:15:21", turn, "src/a.txt", 100);
        assert_eq!(
            all,
            "#3/6 · 22:15:21 · turn 2/5 · 4 files · +23 -7 · src/a.txt"
        );
        // Less room: the path is shortened from the left first...
        let tight = position_text(3, 6, "22:15:21", turn, "src/deeply/nested/a.txt", 63);
        assert!(tight.ends_with(" · …/nested/a.txt"), "{tight}");
        // ...then dropped, then the time, then the turn info.
        let no_path = position_text(3, 6, "22:15:21", turn, "src/a.txt", 50);
        assert_eq!(no_path, "#3/6 · 22:15:21 · turn 2/5 · 4 files · +23 -7");
        let no_time = position_text(3, 6, "22:15:21", turn, "src/a.txt", 40);
        assert_eq!(no_time, "#3/6 · turn 2/5 · 4 files · +23 -7");
        assert_eq!(
            position_text(3, 6, "22:15:21", turn, "src/a.txt", 10),
            "#3/6"
        );
        // Without turn info (no snapshots to group) it is the old layout.
        assert_eq!(
            position_text(3, 6, "22:15:21", None, "src/a.txt", 60),
            "#3/6 · 22:15:21 · src/a.txt"
        );
        for room in 0..120 {
            let text = position_text(3, 6, "22:15:21", turn, "src/deeply/nested/a.txt", room);
            assert!(text.chars().count() <= room.max(4), "{room}: {text}");
        }
    }

    #[test]
    fn status_line_always_fits_and_never_cuts_a_word() {
        let root = Path::new("/home/me/projects/rewind");
        let hint_texts: Vec<&str> = HINTS.iter().map(|(_, t)| *t).collect();
        for narrow in [false, true] {
            for width in 0..=200 {
                let line = status_line(root, 12, "start", width, narrow);
                assert!(line.chars().count() <= width, "w{width}: {line:?}");
                // Always ends on a complete hint or the snapshot count.
                let whole = line.is_empty()
                    || line.ends_with("snapshots")
                    || line.ends_with("baseline start")
                    || hint_texts.iter().any(|t| line.ends_with(t));
                assert!(whole, "w{width}: {line:?}");
            }
        }
        let wide = status_line(root, 12, "start", 200, false);
        assert!(wide.starts_with("watching /home/me/projects/rewind · 12 snapshots · "));
        assert!(!wide.contains("Tab"));
        for t in hint_texts.iter().filter(|t| !t.starts_with("Tab")) {
            assert!(wide.contains(t), "{t}");
        }
        // Squeezed: least important hints go first, `q quit` and `? help` last.
        let tight = status_line(root, 12, "start", 50, true);
        assert!(
            tight.contains("q quit") && tight.contains("? help"),
            "{tight}"
        );
        assert!(
            !tight.contains("j/k scroll") && !tight.contains("v mode"),
            "{tight}"
        );
        assert!(status_line(root, 12, "start", 150, true).contains("Tab files"));
    }

    #[test]
    fn renders_two_panes_and_status() {
        let mut h = History::new();
        h.set_start(PathBuf::from("src/a.txt"), "one\ntwo\nthree\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(
            Path::new("src/a.txt"),
            Some("one\nTWO\nthree\nfour\n".into()),
        );
        h.record(Path::new("b.txt"), Some("hello\nworld\n".into()));
        let app = App::new(PathBuf::from("/proj"), h);

        let screen = render(&app, 80, 20);
        println!("{screen}");

        assert!(screen.contains("Changed files"));
        assert!(screen.contains(">● b.txt +2 -0"));
        assert!(screen.contains("src/a.txt +2 -1"));
        assert!(screen.contains("b.txt · snapshot #2 · created [step]"));
        assert!(screen.contains("+hello"));
        assert!(screen.contains("@@ -0,0 +1,2 @@"));
        assert!(
            screen.contains("2 snapshots · baseline start · "),
            "{screen}"
        );
        assert!(screen.contains("q quit"));
    }

    #[test]
    fn renders_timeline_with_playhead_at_3() {
        let app = fake_app();
        let screen = render(&app, 100, 24);
        println!("{screen}");

        // Only files changed up to #3, with totals as of #3; ● on #3's file.
        assert!(screen.contains(">● src/a.txt +2 -1"));
        assert!(screen.contains("notes.md +1 -0"));
        assert!(!screen.contains("b.rs +"));
        // Diff pane shows snapshot #3 against #1.
        assert!(screen.contains("src/a.txt · snapshot #3 · modified [step]"));
        assert!(screen.contains("+four"));
        // Timeline: ticks (blank gaps before #4 and #6), info line, badge.
        assert!(screen.contains("││┃ ││ │"), "ticks with gaps:\n{screen}");
        assert!(
            screen.contains("#3/6 · 22:15:21 · turn 1/3 · 2 files · +3 -1 · src/a.txt"),
            "{screen}"
        );
        assert!(screen.contains("‖ PAUSED · 3 new →"));
    }

    #[test]
    fn session_mode_shows_in_the_title() {
        let mut app = fake_app();
        press(&mut app, KeyCode::Char('v')); // step -> turn
        press(&mut app, KeyCode::Char('v')); // turn -> session
        let screen = render(&app, 100, 24);
        assert!(
            screen.contains("snapshot #3 · modified [session]"),
            "{screen}"
        );
        assert!(!screen.contains("[step]"));
    }

    #[test]
    fn renders_live_badge_and_loading_state() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(WatchMsg::StartFile("a".into(), "x".into()));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("Loading baseline… 1 file"));
        app.apply(WatchMsg::BaselineDone {
            files: 1,
            source: crate::snapshot::BaselineSource::Start,
            note: None,
        });
        app.apply(WatchMsg::Changed("a".into(), Some("y".into())));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("● LIVE"));
        assert!(!screen.contains("Loading"));
    }

    #[test]
    fn renders_error_and_skip_in_status_bar() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(WatchMsg::Error("disk on fire".into()));
        let screen = render(&app, 80, 20);
        assert!(screen.contains("error: disk on fire"));
        app.apply(WatchMsg::Skipped("pic.png".into()));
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

    // Column of the first `┐` on the top row = the file list's right edge.
    fn list_right_edge(screen: &str) -> usize {
        screen
            .lines()
            .next()
            .unwrap()
            .chars()
            .position(|c| c == '┐')
            .unwrap()
    }

    #[test]
    fn file_list_width_follows_the_breakpoints() {
        let app = fake_app();
        // 140 columns: 30% = 42 wide, so the `┐` is in column 41.
        assert_eq!(list_right_edge(&render(&app, 140, 30)), 41);
        // 90 columns: exactly 24 wide, so column 23.
        assert_eq!(list_right_edge(&render(&app, 90, 24)), 23);
        assert_eq!(list_right_edge(&render(&app, 99, 24)), 23);
        // 60 columns: the list is hidden, only the diff pane's border shows.
        let narrow = render(&app, 60, 20);
        assert!(!narrow.contains("Changed files"));
        assert!(narrow.contains("src/a.txt · snapshot #3"));
    }

    #[test]
    fn narrow_frame_60x20_with_and_without_overlay() {
        let mut app = deep_app();
        let closed = render(&app, 60, 20);
        println!("--- 60x20, file list hidden\n{closed}");
        assert!(!closed.contains("Changed files"));
        assert!(
            closed.contains("Tab files"),
            "narrow status mentions Tab:\n{closed}"
        );
        assert_eq!(closed.lines().count(), 20);

        press(&mut app, KeyCode::Tab);
        let open = render(&app, 60, 20);
        println!("--- 60x20, Tab pressed (overlay)\n{open}");
        assert!(open.contains("Changed files"));
        assert!(open.contains("README.md"));
        // The overlay covers the left of the diff pane; its right part (the
        // end of the title) is still visible.
        assert!(open.contains("modified [step]"));
    }

    #[test]
    fn medium_frame_90x24_shortens_paths() {
        let app = deep_app();
        let screen = render(&app, 90, 24);
        println!("--- 90x24\n{screen}");
        assert_eq!(list_right_edge(&screen), 23);
        // The 24-column list shows the file name whole, folders cut on the left.
        assert!(screen.contains("…/snapshot.rs"), "{screen}");
        assert!(!screen.contains("…shot.rs"));
        assert!(screen.contains("README.md"));
    }

    #[test]
    fn wide_frame_140x30() {
        let app = deep_app();
        let screen = render(&app, 140, 30);
        // Plenty of room: nothing shortened.
        assert!(screen.contains("src/deeply/nested/folder/snapshot.rs"));
        assert!(screen.contains("watching /home/me/projects/rewind · 3 snapshots"));
        assert_eq!(screen.lines().count(), 30);
    }

    #[test]
    fn help_popup_lists_every_key_and_closes_on_any_key() {
        let mut app = fake_app();
        press(&mut app, KeyCode::Char('?'));
        let screen = render(&app, 100, 30);
        println!("{screen}");
        for needle in [
            "Help",
            "select a file",
            "jump 10 snapshots",
            "first snapshot",
            "back to live",
            "scroll the diff down",
            "compare mode: step, turn, session",
            "previous / next turn",
            "show / hide the file list",
            "quit",
            "press any key to close",
        ] {
            assert!(screen.contains(needle), "{needle}");
        }
        press(&mut app, KeyCode::Char('x'));
        assert!(!render(&app, 100, 30).contains("press any key to close"));
        // Popups never crash on tiny screens.
        press(&mut app, KeyCode::Char('?'));
        let _ = render(&app, 20, 5);
        let _ = render(&app, 1, 1);
        let _ = render(&app, 0, 0);
    }

    // Emoji are drawn two cells wide in many terminals and break alignment.
    // Every non-ASCII character we draw must be on this list of narrow glyphs
    // and measure exactly one column.
    #[test]
    fn only_single_width_glyphs() {
        const ALLOWED: &str = "│┃┌┐└┘─…·→←↑↓●◦‖✓";
        let mut app = fake_app();
        let mut screens = vec![
            render(&app, 140, 30),
            render(&app, 90, 24),
            render(&app, 60, 20),
        ];
        press(&mut app, KeyCode::Char('v')); // turn mode
        screens.push(render(&app, 100, 24));
        press(&mut app, KeyCode::Char('v')); // session mode
        press(&mut app, KeyCode::Tab);
        screens.push(render(&app, 60, 20));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('?'));
        screens.push(render(&app, 100, 30));
        app.live = true;
        screens.push(render(&app, 100, 24));
        screens.push(render(&git_session_app(), 100, 24));
        for screen in screens {
            for c in screen.chars().filter(|c| !c.is_ascii() && *c != '\n') {
                assert!(
                    ALLOWED.contains(c),
                    "unexpected glyph {c:?} (U+{:04X})",
                    c as u32
                );
                assert_eq!(
                    Span::raw(c.to_string()).width(),
                    1,
                    "{c:?} is not one column wide"
                );
            }
        }
    }

    // 8 snapshots in 3 turns: indexes 0-2 | 3-5 | 6-7 (seconds 0,1,2 |
    // 10,11,12 | 30,31). Playhead on index 4 (#5), in turn 2.
    fn turns_frame_app() -> App {
        use chrono::{Local, TimeDelta, TimeZone};
        let mut h = History::new();
        h.set_start(PathBuf::from("src/a.rs"), "fn a() {}\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.set_start(PathBuf::from("README.md"), "# Rewind\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        let rec = |h: &mut History, path: &str, text: &str| {
            h.record(Path::new(path), Some(text.to_string()));
        };
        rec(&mut h, "src/a.rs", "fn a() {}\nfn b() {}\n"); // 1  turn 1
        rec(&mut h, "README.md", "# Rewind\nA time machine.\n"); // 2
        rec(&mut h, "src/a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n"); // 3
        rec(&mut h, "src/b.rs", "pub fn hello() {}\n"); // 4  turn 2
        rec(&mut h, "src/a.rs", "fn a() { 1 }\nfn b() {}\nfn c() {}\n"); // 5
        rec(&mut h, "src/b.rs", "pub fn hello() {}\npub fn bye() {}\n"); // 6
        rec(&mut h, "README.md", "# Rewind\nA time machine.\nUsage.\n"); // 7  turn 3
        rec(&mut h, "src/c.rs", "// c\n"); // 8
        let secs = [0, 1, 2, 10, 11, 12, 30, 31];
        for (snap, s) in h.snapshots.iter_mut().zip(secs) {
            snap.time =
                Local.with_ymd_and_hms(2026, 12, 15, 22, 15, 19).unwrap() + TimeDelta::seconds(s);
        }
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.set_playhead(4);
        app.live = false;
        app.mode = crate::app::CompareMode::Turn;
        app
    }

    #[test]
    fn turn_mode_frame_100x24() {
        use ratatui::style::Modifier;
        let app = turns_frame_app();
        let screen = render(&app, 100, 24);
        println!("{screen}");

        // Only the files touched in turn 2 so far (#4, #5): a.rs and b.rs.
        assert!(screen.contains(">● src/a.rs +1 -1"), "{screen}");
        assert!(screen.contains("src/b.rs +1 -0"));
        assert!(!screen.contains("README.md +"), "{screen}");
        assert!(!screen.contains("c.rs +"));
        // Title and info line.
        assert!(screen.contains("src/a.rs · snapshot #5 · modified [turn 2/3]"));
        assert!(screen.contains("#5/8 · 22:15:30 · turn 2/3 · 2 files · +2 -1 · src/a.rs"));
        assert!(screen.contains("‖ PAUSED · 3 new →"));
        // Ticks: turn 1, gap, turn 2 (playhead on its 2nd tick), gap, turn 3.
        assert!(screen.contains("│││ │┃│ ││"), "{screen}");

        // The ticks of the playhead's turn (and only those) are underlined.
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let tick_row = 24 - 3; // the row above the info line and the status bar
        let underlined: Vec<u16> = (0..100)
            .filter(|&x| buf[(x, tick_row)].modifier.contains(Modifier::UNDERLINED))
            .collect();
        println!("underlined tick columns: {underlined:?}");
        assert_eq!(underlined, [4, 5, 6]);
        let reversed: Vec<u16> = (0..100)
            .filter(|&x| buf[(x, tick_row)].modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(reversed, [5]);
    }

    #[test]
    fn reviewed_files_get_a_check_and_the_list_counts_them() {
        let mut app = turns_frame_app(); // turn 2: a.rs (selected) and b.rs
        let screen = render(&app, 100, 24);
        assert!(screen.contains("Changed files 0/2 ✓"), "{screen}");
        assert!(!screen.contains("✓ reviewed"));
        press(&mut app, KeyCode::Char('m'));
        let screen = render(&app, 100, 24);
        println!("{screen}");
        assert!(screen.contains("Changed files 1/2 ✓"), "{screen}");
        assert!(screen.contains(">✓ src/a.rs +1 -1"), "{screen}");
        assert!(screen.contains("[turn 2/3] · ✓ reviewed"), "{screen}");
    }

    #[test]
    fn risky_files_get_a_red_bang_and_the_reason_above_the_diff() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.history
            .record(Path::new("src/a.rs"), Some("fn a() {}\n".into()));
        app.history
            .record(Path::new(".env"), Some("KEY=1\n".into()));
        app.playhead = 1;
        let screen = render(&app, 100, 24);
        println!("{screen}");
        assert!(screen.contains(">●!.env +1 -0"), "{screen}");
        assert!(screen.contains("  src/a.rs +1 -0"), "{screen}");
        assert!(
            screen.contains("│! secrets file: may hold passwords or keys"),
            "{screen}"
        );
        // The flag and the name are red.
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let row = (0..24)
            .find(|&y| {
                (0..30)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .contains(".env")
            })
            .unwrap();
        let bang = (0..30).find(|&x| buf[(x, row)].symbol() == "!").unwrap();
        assert_eq!(buf[(bang, row)].fg, Color::Red);
        assert_eq!(buf[(bang + 1, row)].fg, Color::Red);
    }

    #[test]
    fn dismissed_flags_are_dimmed_not_hidden() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.history
            .record(Path::new(".env"), Some("KEY=1\n".into()));
        press(&mut app, KeyCode::Char('d'));
        let screen = render(&app, 100, 24);
        assert!(
            screen.contains("! secrets file: may hold passwords or keys (dismissed)"),
            "{screen}"
        );
        assert!(screen.contains(">●!.env +1 -0"), "{screen}");
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let bang = (0..30).find(|&x| buf[(x, 1)].symbol() == "!").unwrap();
        assert!(buf[(bang, 1)].modifier.contains(Modifier::DIM));
        assert_ne!(buf[(bang + 1, 1)].fg, Color::Red);
    }

    #[test]
    fn live_badge_says_editing_only_while_the_turn_is_in_progress() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.apply(WatchMsg::Changed("a.txt".into(), Some("1\n".into())));
        // The snapshot was just made: the turn is in progress.
        let screen = render(&app, 100, 24);
        assert!(screen.contains("● LIVE … editing"), "{screen}");
        // With a 1 ms gap it is over almost immediately.
        let mut app = app.with_turn_gap(std::time::Duration::from_millis(1));
        std::thread::sleep(std::time::Duration::from_millis(5));
        app.tick();
        let screen = render(&app, 100, 24);
        assert!(screen.contains("● LIVE"));
        assert!(!screen.contains("editing"), "{screen}");
    }

    // Session mode with a git baseline: README.md already differed from HEAD
    // at launch (an uncommitted line), and src/a.rs changed during the session.
    fn git_session_app() -> App {
        use crate::snapshot::BaselineSource;
        let mut h = History::new();
        h.set_start("README.md".into(), "# Rewind\nuncommitted line\n".into());
        h.set_start("src/a.rs".into(), "fn a() {}\n".into());
        h.set_git_baseline("README.md".into(), "# Rewind\n".into());
        h.set_git_baseline("src/a.rs".into(), "fn a() {}\n".into());
        h.finish_baseline(BaselineSource::Git {
            head: "a1b2c3d".into(),
        });
        h.record(Path::new("src/a.rs"), Some("fn a() {}\nfn b() {}\n".into()));
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.mode = crate::app::CompareMode::Session;
        app
    }

    #[test]
    fn session_mode_frame_with_a_pre_existing_change_100x24() {
        let mut app = git_session_app();
        let screen = render(&app, 100, 24);
        println!("{screen}");

        // ● on the file the AI changed this session, ◦ on the pre-existing one.
        assert!(screen.contains(">● src/a.rs +1 -0"), "{screen}");
        assert!(screen.contains(" ◦ README.md +1 -0"), "{screen}");
        assert!(screen.contains("src/a.rs · snapshot #1 · modified [session]"));
        assert!(screen.contains("baseline HEAD a1b2c3d"), "{screen}");

        // Selecting the pre-existing file shows its diff against HEAD.
        press(&mut app, KeyCode::Down);
        let screen = render(&app, 100, 24);
        println!("{screen}");
        assert!(
            screen.contains("README.md · before launch · modified [session]"),
            "{screen}"
        );
        assert!(screen.contains("+uncommitted line"));
    }

    #[test]
    fn the_help_explains_both_baselines_and_the_head_limitation() {
        let mut app = git_session_app();
        press(&mut app, KeyCode::Char('?'));
        let screen = render(&app, 100, 30);
        println!("{screen}");
        for needle in [
            "HEAD a1b2c3d",
            "the last git commit",
            "start",
            "◦ marks changes",
            "not picked up (TODO)",
        ] {
            assert!(screen.contains(needle), "{needle}");
        }
        // The close hint survives even on a short screen.
        assert!(render(&app, 100, 20).contains("press any key to close"));
    }

    #[test]
    fn loading_message_counts_head_files_too() {
        let mut app = App::loading(PathBuf::from("/proj"));
        app.apply(WatchMsg::StartFile("a".into(), "x".into()));
        app.apply(WatchMsg::BaselineFile("a".into(), "w".into()));
        assert!(render(&app, 80, 20).contains("Loading baseline… 1 file from HEAD"));
    }

    // A resumed App with a live snapshot and one found while closed.
    fn resumed_app_with_offline_change() -> App {
        let mut h = History::new();
        h.set_start(PathBuf::from("a.txt"), "one\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.txt"), Some("two\n".into()));
        let mut app = App::new(PathBuf::from("/proj"), h);
        app.apply(WatchMsg::OfflineChanged(
            "b.txt".into(),
            Some("made while closed\n".into()),
        ));
        app
    }

    #[test]
    fn the_diff_title_says_while_closed_for_offline_snapshots_only() {
        let mut app = resumed_app_with_offline_change();
        let screen = render(&app, 100, 24);
        println!("{screen}");
        assert!(screen.contains("b.txt · snapshot #2 · while closed · created"));
        press(&mut app, KeyCode::Left);
        let screen = render(&app, 100, 24);
        assert!(screen.contains("a.txt · snapshot #1 · modified"));
        assert!(!screen.contains("while closed"));
    }

    #[test]
    fn offline_ticks_are_dim_with_a_gap_before_them() {
        let app = resumed_app_with_offline_change();
        let (w, h) = (100u16, 24u16);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let row = h - 3; // the tick row: just above the 2-line timeline info and status
        let cell = |x: u16| &buf[(x, row)];
        // tick 1 (live), a blank gap, tick 2 (offline, the playhead).
        assert_eq!(cell(0).symbol(), "│");
        assert_eq!(cell(1).symbol(), " ");
        assert_eq!(cell(2).symbol(), "┃");
        assert!(!cell(0).modifier.contains(Modifier::DIM));
        assert!(cell(2).modifier.contains(Modifier::DIM));
    }

    #[test]
    fn counts_are_singular_when_there_is_one() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.history.record(Path::new("a.txt"), Some("x\n".into()));
        let screen = render(&app, 120, 24);
        assert!(screen.contains("1 snapshot ·"), "{screen}");
        assert!(!screen.contains("1 snapshots"));
        assert!(screen.contains("turn 1/1 · 1 file · +1 -0"), "{screen}");
        assert!(!screen.contains("1 files"));
        // And plural for other numbers, including zero.
        assert!(status_line(Path::new("/p"), 0, "start", 200, false).contains("0 snapshots"));
        assert!(status_line(Path::new("/p"), 2, "start", 200, false).contains("2 snapshots"));
    }

    #[test]
    fn the_help_shows_the_size_of_saved_history_or_that_nothing_is_saved() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        press(&mut app, KeyCode::Char('?'));
        let screen = render(&app, 100, 24);
        assert!(screen.contains("Not saved (--no-save)"), "{screen}");

        let root = crate::git::tests::temp("ui-help-size");
        let store = crate::store::Store::new(&root);
        let meta = crate::store::Meta::new(&root, std::time::Duration::from_secs(3));
        let (saver, _) = crate::store::Saver::fresh(&store, meta, 200_000_000).unwrap();
        app.saved = Some(saver.info());
        saver.finish();
        let screen = render(&app, 100, 24);
        println!("{screen}");
        assert!(screen.contains("Saved in .difftrail/:"), "{screen}");
        assert!(
            screen.contains("of 200.0 MB (--max-history-mb)"),
            "{screen}"
        );
        // The whole popup, including its close hint, fits a 24-row screen.
        assert!(screen.contains("press any key to close"));
    }

    #[test]
    fn restore_popup_fits_60x20() {
        let mut app = fake_app();
        app.pending_restore = Some(PendingRestore {
            path: PathBuf::from("src/a.txt"),
            from_id: 1,
            target: "one\nTWO\nthree\n".to_string(),
            what: "+1 -1 lines".to_string(),
        });
        let screen = render(&app, 60, 20);
        println!("{screen}");
        assert!(screen.contains("Restore"));
        assert!(screen.contains("src/a.txt"));
        assert!(screen.contains("restore to #1 (22:15:19)"));
        assert!(screen.contains("+1 -1 lines"));
        assert!(screen.contains("y restore"));
        assert_eq!(screen.lines().count(), 20);
    }

    #[test]
    fn restore_popup_with_a_short_path_still_shows_the_whole_footer() {
        // A short path alone would make a narrower box than the bottom hint
        // needs; the box must still widen to fit "any other key cancels".
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.history.record(Path::new("a.txt"), Some("x\n".into()));
        app.pending_restore = Some(PendingRestore {
            path: PathBuf::from("a.txt"),
            from_id: 1,
            target: "y\n".to_string(),
            what: "overwrite".to_string(),
        });
        let screen = render(&app, 80, 20);
        println!("{screen}");
        assert!(screen.contains("any other key cancels"), "{screen}");
    }

    #[test]
    fn restore_popup_warns_when_the_ai_is_still_editing() {
        let mut app = App::new(PathBuf::from("/proj"), History::new());
        app.history.record(Path::new("a.txt"), Some("x\n".into()));
        app.live = true; // just made: is_editing() is true
        app.pending_restore = Some(PendingRestore {
            path: PathBuf::from("a.txt"),
            from_id: 1,
            target: "y\n".to_string(),
            what: "overwrite".to_string(),
        });
        let screen = render(&app, 80, 20);
        println!("{screen}");
        assert!(screen.contains("still editing"));
    }

    #[test]
    fn rewind_popup_with_many_files_fits_60x20() {
        use crate::restore::{Change, PlannedFile};
        let mut app = fake_app();
        // 30 files: 3 deletes and 27 restores. Far more than 20 rows.
        let files: Vec<PlannedFile> = (0..30)
            .map(|i| {
                let gone = i < 3;
                PlannedFile {
                    path: PathBuf::from(format!("src/file{i:02}.rs")),
                    target: if gone { None } else { Some("x\n".to_string()) },
                    change: if gone {
                        Change::Delete
                    } else {
                        Change::Restore {
                            added: 3,
                            removed: 8,
                        }
                    },
                }
            })
            .collect();
        app.pending_rewind = Some(PendingRewind {
            playhead_id: 1,
            files,
        });
        let screen = render(&app, 60, 20);
        println!("{screen}");
        assert!(screen.contains("Rewind 30 files to #1 (22:15:19)?"));
        assert!(screen.contains("3 files will be deleted"));
        assert!(screen.contains("delete"));
        assert!(screen.contains("restore +3 -8"));
        assert!(screen.contains("src/file00.rs"));
        assert!(screen.contains("... and "), "{screen}");
        assert!(!screen.contains("src/file29.rs"));
        assert!(screen.contains("y rewind · any other key cancels"));
        assert_eq!(screen.lines().count(), 20);
    }

    #[test]
    fn rewind_popup_lists_everything_when_it_fits_and_says_one_file_singular() {
        use crate::restore::{Change, PlannedFile};
        let mut app = fake_app();
        app.pending_rewind = Some(PendingRewind {
            playhead_id: 1,
            files: vec![PlannedFile {
                path: PathBuf::from("a.txt"),
                target: None,
                change: Change::Delete,
            }],
        });
        let screen = render(&app, 60, 20);
        assert!(screen.contains("Rewind 1 file to #1"), "{screen}");
        assert!(screen.contains("1 file will be deleted"), "{screen}");
        assert!(!screen.contains("more"));
    }

    #[test]
    fn sizes_are_formatted_for_people() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1_500), "1.5 KB");
        assert_eq!(format_size(2_400_000), "2.4 MB");
        assert_eq!(format_size(200_000_000), "200.0 MB");
        assert_eq!(format_size(u64::MAX), "no limit");
    }
}
