// Rewind: watch a folder, record real changes as snapshots, show diffs.
// Default is a full-screen terminal UI (ratatui); `--log` prints to stdout.
// `--turn-gap <seconds>` sets how long a pause starts a new turn (default 3).
// `--baseline auto|git|start` picks what session mode compares against.
//
// Threads: a worker thread (watcher.rs) watches and reads files and sends
// messages; this main thread owns all the state (History) and the screen.
//
// RULE: nothing may print while the TUI is up (it would scroll the screen and
// stack copies of it). Only logmode.rs prints; tests/no_prints.rs enforces it.
// Use `--debug-log <file>` for debugging output instead.
//
// Crates are Rust libraries listed in Cargo.toml. We use:
//   - notify: tells us when files change
//   - ctrlc:  lets us react to Ctrl+C in --log mode
//   - chrono: local time (std only knows UTC)
//   - similar: computes diffs; ratatui: draws the terminal UI

mod app;
mod debuglog;
mod diff;
mod git;
mod logmode;
mod rules;
mod snapshot;
mod timeline;
mod turns;
mod ui;
mod watcher;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use app::App;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use watcher::WatchMsg;

// How long we wait for the worker thread to finish at shutdown.
const JOIN_TIMEOUT: Duration = Duration::from_secs(1);

// `Result<T, E>` is Rust's way of saying "this might fail". `Box<dyn Error>`
// means "any kind of error", which keeps this beginner-friendly.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Arguments after the program name. `--log`, `--no-diff` are flags and
    // `--debug-log <file>` takes a value; the first other argument is the folder.
    let mut log_mode = false;
    let mut show_diff = true;
    let mut debug_log: Option<String> = None;
    let mut turn_gap = turns::DEFAULT_GAP;
    let mut baseline_mode = git::BaselineMode::Auto;
    let mut path_arg: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--log" => log_mode = true,
            "--no-diff" => show_diff = false,
            "--baseline" => {
                let text = args.next().ok_or("--baseline needs auto, git or start")?;
                baseline_mode = git::BaselineMode::parse(&text).ok_or_else(|| {
                    format!("--baseline: '{text}' is not one of auto, git, start")
                })?;
            }
            "--turn-gap" => {
                let text = args.next().ok_or("--turn-gap needs a number of seconds")?;
                let seconds: f64 = text
                    .parse()
                    .map_err(|_| format!("--turn-gap: '{text}' is not a number of seconds"))?;
                // `try_from_secs_f64` rejects negative, NaN and absurdly big values.
                turn_gap = Duration::try_from_secs_f64(seconds)
                    .map_err(|_| format!("--turn-gap: '{text}' is not a valid duration"))?;
            }
            // `args.next()` takes the word after the flag.
            "--debug-log" => debug_log = Some(args.next().ok_or("--debug-log needs a file name")?),
            _ if path_arg.is_none() => path_arg = Some(arg),
            _ => {}
        }
    }
    if let Some(file) = debug_log {
        debuglog::init(std::path::Path::new(&file))?;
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
    // Decide the baseline before starting anything, so a wrong `--baseline git`
    // is reported straight away (the string error becomes the message).
    let baseline = git::resolve(&git::Git::system(), baseline_mode, &root)?;
    let (rx, worker) = watcher::spawn(root.clone(), Arc::clone(&stop), baseline)?;

    if log_mode {
        let result = logmode::run_log(&root, &rx, &stop, show_diff);
        shutdown(&stop, worker);
        result
    } else {
        // `ratatui::init()` switches to the ALTERNATE screen (a separate
        // screen with no scrollback, like vim uses) and raw mode, and
        // installs a panic hook that puts the terminal back.
        let mut terminal = ratatui::init();
        guard_panic_hook();
        let result = run_tui(
            &mut terminal,
            App::loading(root).with_turn_gap(turn_gap),
            &rx,
        );
        // Every way out of `run_tui` (Ok or Err) lands here: tell the worker
        // to stop, give the terminal back right away, then wait (briefly) for
        // the worker. A panic on this thread is restored by ratatui's hook.
        stop.store(true, Ordering::Relaxed);
        ratatui::restore();
        shutdown(&stop, worker);
        result
    }
}

// ratatui's panic hook restores the terminal when ANY thread panics. That is
// wrong for our worker thread: the terminal would be torn down while the main
// thread keeps drawing, and the screen would stack up in the normal buffer.
// So we wrap the hook: only a panic on the main thread restores the terminal;
// a worker panic is logged to the debug file (the worker itself catches it and
// reports it to the status bar).
fn guard_panic_hook() {
    let ratatui_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            ratatui_hook(info);
        } else {
            debuglog::write(format!("panic in worker thread: {info}"));
        }
    }));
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
                Event::Resize(..) => {
                    // The old frame no longer matches the screen size.
                    // `autoresize` notices the new size, clears the screen and
                    // forgets the old frame, so the next draw repaints every
                    // cell. We don't use `terminal.clear()`: it asks the
                    // terminal where the cursor is and waits for an answer,
                    // which fails (and would end the program) if none comes.
                    terminal.autoresize()?;
                    dirty = true;
                }
                _ => {}
            }
        }

        // `try_recv` never waits: it gives Ok(msg) while messages are queued
        // and Err once the channel is empty, which ends the `while let`.
        while let Ok(msg) = rx.try_recv() {
            debuglog::write(msg.describe());
            if app.apply(msg) {
                dirty = true;
            }
        }

        // Lets a status-bar notice expire after a few seconds.
        if app.tick() {
            dirty = true;
        }
    }
    Ok(())
}
