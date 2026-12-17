// `--log` mode: the only place in difftrail that prints to stdout/stderr.
// (So `--help`, `--version` and error messages are printed from here too.)
//
// The full-screen UI owns the terminal, so anything printed while it is up
// would scroll the screen and stack copies of it. Keeping every print in this
// file lets tests/no_prints.rs check that rule automatically. In the TUI,
// messages go through `WatchMsg` -> `App` and appear in the status bar.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::diff::{self, LineKind, diff_text, hunk_header};
use crate::plural;
use crate::snapshot::History;
use crate::store::Saver;
use crate::watcher::WatchMsg;

// Plain ANSI escape codes: terminals treat these byte sequences as colors.
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";
const MAX_DIFF_LINES: usize = 40;

// `difftrail --version`. `CARGO_PKG_VERSION` is the `version` in Cargo.toml,
// baked in when the program is built.
pub fn print_version() {
    println!("difftrail {}", env!("CARGO_PKG_VERSION"));
}

// `difftrail --help`.
pub fn print_help() {
    println!(
        "difftrail {version}
Watch a folder while an AI coding partner edits it, and review every change.

Usage: difftrail [options] [folder]     (folder defaults to the current one)

Options:
  --baseline auto|git|start  compare with the last git commit (git), the files
                             when difftrail started (start), or git if possible (auto)
  --turn-gap <seconds>       how long a pause starts a new turn (default 3)
  --new                      start a fresh session instead of resuming the last one
  --no-save                  keep history in memory only, write nothing to .difftrail/
  --max-history-mb <n>       delete the oldest saved sessions above n MB (default 200)
  --log                      print changes as text instead of the full-screen view
  --no-diff                  with --log: list changed files without their diffs
  --debug-log <file>         write debugging details to <file>
  -h, --help                 show this help
  -V, --version              show the version (also -v, -version, version)",
        version = env!("CARGO_PKG_VERSION")
    );
}

// An error that stopped difftrail, in plain words, on stderr.
pub fn print_error(message: &str) {
    eprintln!("difftrail: {message}");
}

// The old stdout mode, kept for debugging. It uses the same worker thread,
// so files are read in exactly one place.
pub fn run_log(
    root: &Path,
    rx: &Receiver<WatchMsg>,
    stop: &Arc<AtomicBool>,
    show_diff: bool,
    mut history: History,
    saver: Option<&Saver>,
    notes: &[String], // things worth telling the user once at startup
) -> Result<(), Box<dyn std::error::Error>> {
    // Ctrl+C just sets the same stop flag the worker uses. The closure gets
    // its own Arc (`move` transfers ownership of that clone into it).
    let stop_for_handler = Arc::clone(stop);
    ctrlc::set_handler(move || stop_for_handler.store(true, Ordering::Relaxed))?;
    println!("Watching {} (Ctrl+C to stop)", root.display());
    for note in notes {
        println!("{note}");
    }

    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => log_msg(msg, &mut history, show_diff, saver),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    while let Ok(msg) = rx.try_recv() {
        log_msg(msg, &mut history, show_diff, saver);
    }
    println!(
        "Recorded {} across {}",
        plural::count(history.snapshots.len(), "snapshot"),
        plural::count(history.files_with_snapshots(), "file")
    );
    println!("Stopping.");
    Ok(())
}

fn log_msg(msg: WatchMsg, history: &mut History, show_diff: bool, saver: Option<&Saver>) {
    // Same order as in the TUI: save start/baseline files, apply, then save
    // whatever snapshots that produced.
    if let Some(saver) = saver {
        saver.observe(&msg);
    }
    let before = history.snapshots.len();
    log_one(msg, history, show_diff);
    if let Some(saver) = saver {
        saver.save_new(&history.snapshots[before..]);
        if let Some(problem) = saver.take_error() {
            eprintln!("watch error: {problem}");
        }
    }
}

fn log_one(msg: WatchMsg, history: &mut History, show_diff: bool) {
    // `match` on an enum: Rust makes us handle every variant.
    match msg {
        WatchMsg::StartFile(path, text) => history.set_start(path, text),
        WatchMsg::BaselineFile(path, text) => history.set_git_baseline(path, text),
        WatchMsg::BaselineDone {
            files,
            source,
            note,
        } => {
            history.finish_baseline(source);
            println!(
                "Baseline: {} (baseline {})",
                plural::count(files, "file"),
                history.baseline_label()
            );
            if let Some(note) = note {
                println!("{note}");
            }
        }
        WatchMsg::Changed(path, contents) => {
            if let Some(snap) = history.record(&path, contents) {
                let id = snap.id;
                print_snapshot(history, id, show_diff);
            }
        }
        WatchMsg::OfflineChanged(path, contents) => {
            if let Some(snap) = history.record_offline(&path, contents) {
                let id = snap.id;
                print_snapshot(history, id, show_diff);
            }
        }
        WatchMsg::CaughtUp { changed: n } => {
            println!("Resumed: {} while closed", plural::count(n, "change"));
        }
        WatchMsg::Skipped(path) => println!("skipped binary/large: {}", path.display()),
        WatchMsg::Error(e) => eprintln!("watch error: {e}"),
    }
}

fn print_snapshot(history: &History, id: usize, show_diff: bool) {
    let Some(snap) = history.get(id) else { return };
    let before = history.before(id);
    let d = diff_text(before.unwrap_or(""), snap.contents.as_deref().unwrap_or(""));
    println!(
        "#{id} {} {} {} +{} -{}{}",
        snap.time.format("%H:%M:%S"),
        snap.kind.label(),
        snap.path.display(),
        d.added,
        d.removed,
        if snap.offline { " (while closed)" } else { "" }
    );
    if let Some(from) = snap.restored_from {
        // id 0 means the launch version, which has no snapshot of its own.
        if from == 0 {
            println!("  restored from start");
        } else {
            println!("  restored from #{from}");
        }
    }
    let deleted = before.is_some() && snap.contents.is_none();
    for risk in crate::risk::assess(&snap.path, &d, deleted) {
        println!("{RED}  ! {}{RESET}", risk.describe());
    }
    if show_diff {
        print_diff(&d);
    }
}

fn print_diff(d: &diff::FileDiff) {
    let mut printed = 0;
    let total = d.rendered_lines(); // so we can say how many were cut

    'hunks: for hunk in &d.hunks {
        if printed == MAX_DIFF_LINES {
            break;
        }
        println!("{CYAN}{}{RESET}", hunk_header(hunk));
        printed += 1;

        for line in hunk {
            if printed == MAX_DIFF_LINES {
                break 'hunks;
            }
            let (color, prefix) = match line.kind {
                LineKind::Added => (GREEN, '+'),
                LineKind::Removed => (RED, '-'),
                LineKind::Context => (DIM, ' '),
            };
            println!("{color}{prefix}{}{RESET}", line.text);
            printed += 1;
        }
    }
    if printed < total {
        println!("{DIM}… {} more lines{RESET}", total - printed);
    }
}
