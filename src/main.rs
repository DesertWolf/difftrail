// Rewind: watch a folder, record real changes as snapshots, show diffs.
// Default is a full-screen terminal UI (ratatui); `--log` prints to stdout.
//
// Threads: a worker thread (watcher.rs) watches and reads files and sends
// messages; this main thread owns all the state (History) and the screen.
//
// Crates are Rust libraries listed in Cargo.toml. We use:
//   - notify: tells us when files change
//   - ctrlc:  lets us react to Ctrl+C in --log mode
//   - chrono: local time (std only knows UTC)
//   - similar: computes diffs; ratatui: draws the terminal UI

mod app;
mod diff;
mod snapshot;
mod timeline;
mod ui;
mod watcher;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use app::App;
use diff::{LineKind, diff_text, hunk_header};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use snapshot::History;
use watcher::WatchMsg;

// Plain ANSI escape codes for --log mode: terminals treat these as colors.
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";
const MAX_DIFF_LINES: usize = 40;

// How long we wait for the worker thread to finish at shutdown.
const JOIN_TIMEOUT: Duration = Duration::from_secs(1);

// `Result<T, E>` is Rust's way of saying "this might fail". `Box<dyn Error>`
// means "any kind of error", which keeps this beginner-friendly.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Arguments after the program name: `--log` and `--no-diff` are flags;
    // the first other argument is the folder.
    let mut log_mode = false;
    let mut show_diff = true;
    let mut path_arg: Option<String> = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--log" => log_mode = true,
            "--no-diff" => show_diff = false,
            _ if path_arg.is_none() => path_arg = Some(arg),
            _ => {}
        }
    }
    let root: PathBuf = path_arg
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    // `?` means: "if this failed, return the error from main right now;
    // otherwise give me the success value".
    let root = root.canonicalize()?;

    // The stop flag is shared with the worker: setting it asks the thread to
    // finish. `Arc::clone` makes a second owner of the same flag (it does not
    // copy the bool).
    let stop = Arc::new(AtomicBool::new(false));
    let (rx, worker) = watcher::spawn(root.clone(), Arc::clone(&stop));

    if log_mode {
        let result = run_log(&root, &rx, &stop, show_diff);
        shutdown(&stop, worker);
        result
    } else {
        // `ratatui::init()` switches the terminal to full-screen "raw" mode and
        // installs a panic hook that puts it back, so even a crash leaves your
        // shell usable.
        let mut terminal = ratatui::init();
        let result = run_tui(&mut terminal, App::loading(root), &rx);
        // Order matters: tell the worker to stop, give the terminal back to
        // the user right away, then wait (briefly) for the worker.
        stop.store(true, Ordering::Relaxed);
        ratatui::restore();
        shutdown(&stop, worker);
        result
    }
}

// Ask the worker to stop and wait for it, but never longer than JOIN_TIMEOUT.
// `join()` itself can't time out, so we poll `is_finished()` instead.
fn shutdown(stop: &AtomicBool, worker: JoinHandle<()>) {
    stop.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + JOIN_TIMEOUT;
    while !worker.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if worker.is_finished() {
        let _ = worker.join(); // returns at once; it only reports a panic
    }
    // Otherwise we just drop the handle: the thread is detached and the
    // process exit ends it. Better than hanging if notify is slow to stop.
}

// The full-screen UI. Each pass of the loop: wait up to 50ms for a key,
// drain every message the worker has sent, and redraw only if something
// changed (the `dirty` flag), so an idle Rewind uses almost no CPU.
fn run_tui(
    terminal: &mut DefaultTerminal,
    mut app: App,
    rx: &Receiver<WatchMsg>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut dirty = true; // draw the first frame

    while !app.should_quit {
        if dirty {
            // `&app` is a shared borrow: draw can read but not change it.
            terminal.draw(|frame| ui::draw(frame, &app))?;
            dirty = false;
        }

        // `poll` sleeps until a key arrives or 50ms pass, so this loop wakes
        // 20 times a second at most while idle.
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    app.handle_key(key); // `&mut self`: state changes here
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }

        // `try_recv` never waits: it gives Ok(msg) while messages are queued
        // and Err once the channel is empty, which ends the `while let`.
        while let Ok(msg) = rx.try_recv() {
            if app.apply(msg) {
                dirty = true;
            }
        }

        // Lets a status-bar error expire after a few seconds.
        if app.tick() {
            dirty = true;
        }
    }
    Ok(())
}

// The old stdout mode, kept for debugging. It uses the same worker thread,
// so files are read in exactly one place.
fn run_log(
    root: &std::path::Path,
    rx: &Receiver<WatchMsg>,
    stop: &Arc<AtomicBool>,
    show_diff: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Ctrl+C just sets the same stop flag the worker uses. The closure gets
    // its own Arc (`move` transfers ownership of that clone into it).
    let stop_for_handler = Arc::clone(stop);
    ctrlc::set_handler(move || stop_for_handler.store(true, Ordering::Relaxed))?;
    println!("Watching {} (Ctrl+C to stop)", root.display());

    let mut history = History::new();
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => log_msg(msg, &mut history, show_diff),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    while let Ok(msg) = rx.try_recv() {
        log_msg(msg, &mut history, show_diff);
    }
    println!(
        "Recorded {} snapshots across {} files",
        history.snapshots.len(),
        history.files_with_snapshots()
    );
    println!("Stopping.");
    Ok(())
}

fn log_msg(msg: WatchMsg, history: &mut History, show_diff: bool) {
    // `match` on an enum: Rust makes us handle every variant.
    match msg {
        WatchMsg::BaselineFile(path, text) => history.set_baseline(path, text),
        WatchMsg::BaselineDone(n) => println!("Baseline: {n} files"),
        WatchMsg::Changed(path, contents) => {
            if let Some(snap) = history.record(&path, contents) {
                let id = snap.id;
                print_snapshot(history, id, show_diff);
            }
        }
        WatchMsg::Skipped(path) => println!("skipped binary/large: {}", path.display()),
        WatchMsg::Error(e) => eprintln!("watch error: {e}"),
    }
}

fn print_snapshot(history: &History, id: usize, show_diff: bool) {
    let Some(snap) = history.get(id) else { return };
    let d = diff_text(
        history.before(id).unwrap_or(""),
        snap.contents.as_deref().unwrap_or(""),
    );
    println!(
        "#{id} {} {} {} +{} -{}",
        snap.time.format("%H:%M:%S"),
        snap.kind.label(),
        snap.path.display(),
        d.added,
        d.removed
    );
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
