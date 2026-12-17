// difftrail: watch a folder, record real changes as snapshots, show diffs.
// Default is a full-screen terminal UI (ratatui); `--log` prints to stdout.
// `--turn-gap <seconds>` sets how long a pause starts a new turn (default 3).
// `--baseline auto|git|start` picks what session mode compares against.
//
// History is saved in `.difftrail/` inside the watched folder, and the newest
// saved session is resumed at startup:
//   --new               start a fresh session instead of resuming
//   --no-save           keep everything in memory, write nothing
//   --max-history-mb N  delete the oldest sessions above N megabytes (200)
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
mod plural;
mod restore;
mod review;
mod risk;
mod rules;
mod snapshot;
mod store;
mod timeline;
mod turns;
mod ui;
mod watcher;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use app::App;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use store::Saver;
use watcher::{Startup, WatchMsg};

// How long we wait for the worker thread to finish at shutdown.
const JOIN_TIMEOUT: Duration = Duration::from_secs(1);

// `Result<T, E>` is Rust's way of saying "this might fail". `Box<dyn Error>`
// means "any kind of error", which keeps this beginner-friendly.
//
// `main` itself only runs `run` and, if it failed, prints the error in plain
// words (Rust's default would show debug output like `Os { code: 2, ... }`)
// and exits with code 1, which tells scripts that something went wrong.
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            logmode::print_error(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Arguments after the program name. `--log`, `--no-diff` are flags and
    // `--debug-log <file>` takes a value; the first other argument is the folder.
    let mut log_mode = false;
    let mut show_diff = true;
    let mut debug_log: Option<String> = None;
    let mut turn_gap: Option<Duration> = None;
    let mut new_session = false;
    let mut no_save = false;
    let mut max_history_mb: u64 = 200;
    let mut baseline_mode = git::BaselineMode::Auto;
    let mut path_arg: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                logmode::print_help();
                return Ok(());
            }
            // Forgiving on purpose: people try -v, -version and `version` too.
            // (A folder literally named "version" can still be watched as
            // `./version`.)
            "--version" | "-V" | "-v" | "-version" | "version" => {
                logmode::print_version();
                return Ok(());
            }
            "--log" => log_mode = true,
            "--no-diff" => show_diff = false,
            "--baseline" => {
                let text = args.next().ok_or("--baseline needs auto, git or start")?;
                baseline_mode = git::BaselineMode::parse(&text).ok_or_else(|| {
                    format!("--baseline: '{text}' is not one of auto, git, start")
                })?;
            }
            "--new" => new_session = true,
            "--no-save" => no_save = true,
            "--max-history-mb" => {
                let text = args.next().ok_or("--max-history-mb needs a number")?;
                max_history_mb = text.parse().map_err(|_| {
                    format!("--max-history-mb: '{text}' is not a whole number of megabytes")
                })?;
            }
            "--turn-gap" => {
                let text = args.next().ok_or("--turn-gap needs a number of seconds")?;
                let seconds: f64 = text
                    .parse()
                    .map_err(|_| format!("--turn-gap: '{text}' is not a number of seconds"))?;
                // `try_from_secs_f64` rejects negative, NaN and absurdly big values.
                turn_gap = Some(
                    Duration::try_from_secs_f64(seconds)
                        .map_err(|_| format!("--turn-gap: '{text}' is not a valid duration"))?,
                );
            }
            // `args.next()` takes the word after the flag.
            "--debug-log" => debug_log = Some(args.next().ok_or("--debug-log needs a file name")?),
            _ if arg.starts_with('-') => {
                return Err(format!("unknown option '{arg}' (see difftrail --help)").into());
            }
            _ if path_arg.is_none() => path_arg = Some(arg),
            _ => return Err(format!("only one folder can be watched, got '{arg}' too").into()),
        }
    }
    if let Some(file) = debug_log {
        debuglog::init(std::path::Path::new(&file))
            .map_err(|e| format!("--debug-log: can't write {file}: {e}"))?;
    }
    let root: PathBuf = path_arg
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    // `?` means: "if this failed, return the error from main right now;
    // otherwise give me the success value".
    // `dunce` is like `canonicalize` but on Windows it avoids the odd
    // `\\?\C:\...` form, which git and people find hard to read.
    let root = match dunce::canonicalize(&root) {
        Ok(path) if path.is_dir() => path,
        Ok(path) => return Err(format!("not a folder: {}", path.display()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("folder not found: {}", root.display()).into());
        }
        Err(e) => return Err(format!("can't open {}: {e}", root.display()).into()),
    };

    // The stop flag is shared with the worker: setting it asks the thread to
    // finish. `Arc::clone` makes a second owner of the same flag (it does not
    // copy the bool).
    let stop = Arc::new(AtomicBool::new(false));
    // Decide the baseline before starting anything, so a wrong `--baseline git`
    // is reported straight away (the string error becomes the message).
    let baseline = git::resolve(&git::Git::system(), baseline_mode, &root)?;

    // Saving: resume the newest saved session, or start a new one.
    let opened = store::open(
        &root,
        &git::Git::system(),
        &store::Options {
            no_save,
            new_session,
            // `saturating_mul` can't overflow: a huge number just means "no limit".
            max_bytes: max_history_mb.saturating_mul(1_000_000),
            baseline_mode,
            turn_gap,
        },
        &baseline,
    );
    let store::Opened {
        saver,
        history,
        reviews,
        turn_gap,
        notes,
    } = opened;
    let saved_info = saver.as_ref().map(Saver::info);

    // A resumed session already has its files; the worker only has to find
    // what changed while we were away. A fresh one reads the baseline.
    let (startup, mut app) = match history {
        Some(history) => {
            let known: HashMap<PathBuf, String> = history
                .latest_files()
                .map(|(path, text)| (path.clone(), store::hash_text(text)))
                .collect();
            (Startup::Resume { known }, App::new(root.clone(), history))
        }
        None => (Startup::Fresh(baseline), App::loading(root.clone())),
    };
    let resumed_history = matches!(startup, Startup::Resume { .. });
    let (rx, worker) = watcher::spawn(root.clone(), Arc::clone(&stop), startup)?;

    if log_mode {
        let history = if resumed_history {
            std::mem::replace(&mut app.history, snapshot::History::new())
        } else {
            snapshot::History::new()
        };
        let result = logmode::run_log(
            &root,
            &rx,
            &stop,
            show_diff,
            history,
            saver.as_ref(),
            &notes,
        );
        shutdown(&stop, worker);
        if let Some(saver) = saver {
            saver.finish();
        }
        result
    } else {
        app = app
            .with_turn_gap(turn_gap)
            .with_saved(saved_info)
            .with_reviews(reviews)
            .with_notes(&notes);
        // `ratatui::init()` switches to the ALTERNATE screen (a separate
        // screen with no scrollback, like vim uses) and raw mode, and
        // installs a panic hook that puts the terminal back.
        let mut terminal = ratatui::init();
        guard_panic_hook();
        let result = run_tui(&mut terminal, &mut app, &rx, saver.as_ref());
        // Every way out of `run_tui` (Ok or Err) lands here: tell the worker
        // to stop, give the terminal back right away, then wait (briefly) for
        // the worker. A panic on this thread is restored by ratatui's hook.
        stop.store(true, Ordering::Relaxed);
        ratatui::restore();
        shutdown(&stop, worker);
        // Changes that arrived in the last moments still belong in the history.
        while let Ok(msg) = rx.try_recv() {
            apply_and_save(&mut app, saver.as_ref(), msg);
        }
        if let Some(saver) = saver {
            saver.finish(); // let the writer thread empty its queue
        }
        result
    }
}

// Give a message to the app, saving what it produces. The saver sees start
// and baseline files first, and the snapshots the app recorded afterwards.
fn apply_and_save(app: &mut App, saver: Option<&Saver>, msg: WatchMsg) -> bool {
    if let Some(saver) = saver {
        saver.observe(&msg);
    }
    let before = app.history.snapshots.len();
    let dirty = app.apply(msg);
    if let Some(saver) = saver {
        saver.save_new(&app.history.snapshots[before..]);
    }
    dirty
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
// changed (the `dirty` flag), so an idle difftrail uses almost no CPU.
fn run_tui(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    rx: &Receiver<WatchMsg>,
    saver: Option<&Saver>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut dirty = true; // draw the first frame

    while !app.should_quit {
        if dirty {
            // `&app` is a shared borrow: draw can read but not change it.
            terminal.draw(|frame| ui::draw(frame, app))?;
            dirty = false;
        }

        // `poll` sleeps until a key arrives or 50ms pass, so this loop wakes
        // 20 times a second at most while idle.
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    // A key may add a snapshot of its own (`r` restores a
                    // file), so save whatever appears, the same way
                    // `apply_and_save` does for the watcher's messages.
                    let before = app.history.snapshots.len();
                    app.handle_key(key); // `&mut self`: state changes here
                    if let Some(saver) = saver {
                        saver.save_new(&app.history.snapshots[before..]);
                        // A key may also have added or taken away review marks.
                        saver.save_marks(app.take_mark_events());
                    }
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
            if apply_and_save(app, saver, msg) {
                dirty = true;
            }
        }
        // The writer thread reports a failure (disk full...) at most once.
        if let Some(problem) = saver.and_then(Saver::take_error) {
            app.apply(WatchMsg::Error(problem));
            dirty = true;
        }

        // Lets a status-bar notice expire after a few seconds.
        if app.tick() {
            dirty = true;
        }
    }
    Ok(())
}
