// Rewind: watch a folder, record real changes as snapshots, show diffs.
// Default is a full-screen terminal UI (ratatui); `--log` prints to stdout.
//
// Crates are Rust libraries listed in Cargo.toml. We use:
//   - notify: tells us when files change
//   - ctrlc:  lets us react to Ctrl+C (default behaviour just kills the process)
//   - chrono: local time (std only knows UTC)
//   - similar: computes diffs; ratatui: draws the terminal UI

// `mod snapshot;` tells Rust "there is a module in src/snapshot.rs". Then
// `use` brings its public items into scope so we can name them directly. Same for `mod diff;`.
mod app;
mod diff;
mod snapshot;
mod ui;

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use app::App;
use diff::{LineKind, diff_text, hunk_header};
use notify::{RecursiveMode, Watcher};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use snapshot::History;

// Folders we never report. A `const` is a value fixed at compile time;
// `&[&str]` means "a borrowed list of string slices".
const IGNORED: &[&str] = &[".git", "target", "node_modules"];
const MAX_FILE_SIZE: u64 = 1024 * 1024; // 1 MB
// Plain ANSI escape codes: terminals treat these byte sequences as colors.
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";
const MAX_DIFF_LINES: usize = 40;
const QUIET_PERIOD: Duration = Duration::from_millis(150);

// What happened when we tried to read a file right now.
enum ReadResult {
    Text(String), // a normal text file
    Missing,      // the file doesn't exist (any more)
    Skip,         // a directory: nothing to do
    TooBigOrBinary,
}

// Collects changed paths until things have been quiet for QUIET_PERIOD.
// A set holds each path once, so a file touched 10 times is handled once.
// BTreeSet keeps the paths sorted, so output order is stable.
struct Debounce {
    pending: BTreeSet<PathBuf>,
    last_event: Instant,
}

impl Debounce {
    fn new() -> Self {
        Debounce {
            pending: BTreeSet::new(),
            last_event: Instant::now(),
        }
    }

    // Note the (non-ignored) paths of one notify event, relative to `root`.
    fn add(&mut self, event: &notify::Event, root: &Path) {
        for path in &event.paths {
            if let Ok(rel) = path.strip_prefix(root)
                && !is_ignored(rel)
            {
                self.pending.insert(rel.to_path_buf());
                self.last_event = Instant::now();
            }
        }
    }

    // Is there a batch whose quiet period has passed?
    fn ready(&self) -> bool {
        !self.pending.is_empty() && self.last_event.elapsed() >= QUIET_PERIOD
    }

    // Hand over the batch and leave the set empty.
    fn take(&mut self) -> BTreeSet<PathBuf> {
        std::mem::take(&mut self.pending)
    }
}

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

    let mut history = History::new();
    // Paths we've already warned about, so each warning prints once.
    let mut warned: HashSet<PathBuf> = HashSet::new();

    baseline(&root, &root, &mut history, &mut warned)?;
    println!("Baseline: {} files", history.tracked_files());

    // A channel is a pipe between threads. notify sends events into `tx`
    // from its own thread; our loop reads them from `rx`.
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(&root, RecursiveMode::Recursive)?;

    if log_mode {
        run_log(&root, history, warned, &rx, show_diff)
    } else {
        // `ratatui::init()` switches the terminal to full-screen "raw" mode and
        // installs a panic hook that puts it back, so even a crash leaves your
        // shell usable. We call `restore()` ourselves when the UI loop ends,
        // whether it succeeded or failed, and only then look at the result.
        let mut terminal = ratatui::init();
        let result = run_tui(
            &mut terminal,
            App::new(root.clone(), history),
            warned,
            &root,
            &rx,
        );
        ratatui::restore();
        result
    }
}

type WatchResult = notify::Result<notify::Event>;

// The full-screen UI. Each pass of the loop: redraw, wait up to 50ms for a
// key, drain file events, process a batch if one is ready. (Immediate mode:
// every pass rebuilds the whole screen from `app`.)
fn run_tui(
    terminal: &mut DefaultTerminal,
    mut app: App,
    mut warned: HashSet<PathBuf>,
    root: &Path,
    rx: &mpsc::Receiver<WatchResult>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut debounce = Debounce::new();

    while !app.should_quit {
        // `&app` is a shared borrow: draw can read but not change it.
        terminal.draw(|frame| ui::draw(frame, &app))?;

        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key); // `&mut self`: this is where state changes
        }

        // `try_recv` never waits: Ok while events are queued, Err when empty.
        while let Ok(result) = rx.try_recv() {
            if let Ok(event) = result {
                debounce.add(&event, root);
            }
        }

        if debounce.ready() {
            let before = app.selection_key();
            // We drop the returned ids: the UI reads `history` directly.
            process_batch(root, debounce.take(), &mut app.history, &mut warned);
            app.restore_selection(before);
        }
    }
    Ok(())
}

// The old stdout mode, kept for debugging.
fn run_log(
    root: &Path,
    mut history: History,
    mut warned: HashSet<PathBuf>,
    rx: &mpsc::Receiver<WatchResult>,
    show_diff: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    })?;
    println!("Watching {} (Ctrl+C to stop)", root.display());

    let mut debounce = Debounce::new();
    loop {
        if stop_rx.try_recv().is_ok() {
            log_batch(root, debounce.take(), &mut history, &mut warned, show_diff);
            println!(
                "Recorded {} snapshots across {} files",
                history.snapshots.len(),
                history.files_with_snapshots()
            );
            println!("Stopping.");
            return Ok(());
        }

        // While nothing is pending, wake every 200ms (to check Ctrl+C).
        // Once something is pending, wait for 150ms of quiet.
        let wait = if debounce.pending.is_empty() {
            Duration::from_millis(200)
        } else {
            QUIET_PERIOD
        };

        // `match` on an enum: Rust makes us handle every case.
        match rx.recv_timeout(wait) {
            Ok(Ok(event)) => debounce.add(&event, root),
            Ok(Err(e)) => eprintln!("watch error: {e}"),
            Err(RecvTimeoutError::Timeout) => {
                log_batch(root, debounce.take(), &mut history, &mut warned, show_diff);
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

// Process a batch and print each new snapshot (log mode only).
fn log_batch(
    root: &Path,
    batch: BTreeSet<PathBuf>,
    history: &mut History,
    warned: &mut HashSet<PathBuf>,
    show_diff: bool,
) {
    let outcome = process_batch(root, batch, history, warned);
    for rel in &outcome.skipped {
        println!("skipped binary/large: {}", rel.display());
    }
    for id in outcome.new_ids {
        print_snapshot(history, id, show_diff);
    }
}

// What a batch produced.
struct Outcome {
    new_ids: Vec<usize>,   // ids of the snapshots recorded
    skipped: Vec<PathBuf>, // newly-seen binary/large files
}

// Handle one batch: read each path as it is NOW and let History decide
// whether anything really changed. We ignore what kind of event it was.
// This function never prints, because the TUI owns the screen.
fn process_batch(
    root: &Path,
    batch: BTreeSet<PathBuf>,
    history: &mut History,
    warned: &mut HashSet<PathBuf>,
) -> Outcome {
    let mut outcome = Outcome {
        new_ids: Vec::new(),
        skipped: Vec::new(),
    };
    for rel in batch {
        let contents = match read_file(&root.join(&rel)) {
            Ok(ReadResult::Text(text)) => Some(text), // `text` is moved into the Option
            Ok(ReadResult::Missing) => None,
            Ok(ReadResult::Skip) => continue,
            Ok(ReadResult::TooBigOrBinary) => {
                if warned.insert(rel.clone()) {
                    outcome.skipped.push(rel);
                }
                continue;
            }
            // Unreadable (permissions, ...): skip it quietly.
            Err(_) => continue,
        };
        // `record` returns Some(&Snapshot) only if something really changed.
        if let Some(snap) = history.record(&rel, contents) {
            outcome.new_ids.push(snap.id);
        }
    }
    outcome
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

fn warn_skipped(rel: &Path, warned: &mut HashSet<PathBuf>) {
    // `insert` returns true only the first time we add a path.
    if warned.insert(rel.to_path_buf()) {
        println!("skipped binary/large: {}", rel.display());
    }
}

// Read a file, telling "missing" apart from real errors.
fn read_file(path: &Path) -> io::Result<ReadResult> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ReadResult::Missing),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        return Ok(ReadResult::Skip);
    }
    if meta.len() > MAX_FILE_SIZE {
        return Ok(ReadResult::TooBigOrBinary);
    }
    match fs::read(path) {
        // `from_utf8` fails if the bytes aren't valid text.
        Ok(bytes) => Ok(match String::from_utf8(bytes) {
            Ok(text) => ReadResult::Text(text),
            Err(_) => ReadResult::TooBigOrBinary,
        }),
        // The file vanished between metadata() and read().
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ReadResult::Missing),
        Err(e) => Err(e),
    }
}

// Walk `dir` (recursively, by calling itself) and load every text file into
// the history as a baseline, without making snapshots.
fn baseline(
    root: &Path,
    dir: &Path,
    history: &mut History,
    warned: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        if is_ignored(rel) {
            continue;
        }
        // Don't follow symlinks, so we can't loop forever.
        let file_type = fs::symlink_metadata(&path)?.file_type();
        if file_type.is_dir() {
            baseline(root, &path, history, warned)?;
        } else if file_type.is_file() {
            match read_file(&path)? {
                ReadResult::Text(text) => history.set_baseline(rel.to_path_buf(), text),
                ReadResult::TooBigOrBinary => warn_skipped(rel, warned),
                ReadResult::Missing | ReadResult::Skip => {}
            }
        }
    }
    Ok(())
}

// True if any folder/file name in the path is in the ignore list.
fn is_ignored(rel: &Path) -> bool {
    rel.components()
        .any(|c| IGNORED.iter().any(|name| c.as_os_str() == *name))
}
