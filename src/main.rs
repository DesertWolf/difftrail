// Rewind step 2: turn raw file events into real snapshots of file contents.
//
// Crates are Rust libraries listed in Cargo.toml. We use:
//   - notify: tells us when files change
//   - ctrlc:  lets us react to Ctrl+C (default behaviour just kills the process)
//   - chrono: local time (std only knows UTC)

// `mod snapshot;` tells Rust "there is a module in src/snapshot.rs". Then
// `use` brings its public items into scope so we can name them directly. Same for `mod diff;`.
mod diff;
mod snapshot;

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use notify::{RecursiveMode, Watcher};
use diff::{LineKind, diff_text};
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

// `Result<T, E>` is Rust's way of saying "this might fail". `Box<dyn Error>`
// means "any kind of error", which keeps this beginner-friendly.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `.nth(1)` is the first real argument; it's an `Option` (Some or None).
    // Collect the arguments after the program name. `--no-diff` is a flag; the
    // first other argument is the folder.
    let mut show_diff = true;
    let mut path_arg: Option<String> = None;
    for arg in std::env::args().skip(1) {
        if arg == "--no-diff" {
            show_diff = false;
        } else if path_arg.is_none() {
            path_arg = Some(arg);
        }
    }
    // `.map(PathBuf::from)` converts inside the Some; `unwrap_or_else` supplies
    // a default when it's None.
    let root: PathBuf = path_arg
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    // `?` means: "if this failed, return the error from main right now;
    // otherwise give me the success value".
    let root = root.canonicalize()?;

    let mut history = History::new();
    // Paths we've already warned about, so each warning prints once.
    // A HashSet is like a HashMap with only keys: "have I seen this?"
    let mut warned: HashSet<PathBuf> = HashSet::new();

    // `&mut` lends these out so the function can change them.
    baseline(&root, &root, &mut history, &mut warned)?;
    println!("Baseline: {} files", history.tracked_files());

    // A channel is a pipe between threads. notify sends events into `tx`
    // from its own thread; our loop reads them from `rx`.
    let (tx, rx) = mpsc::channel();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    })?;

    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    println!("Watching {} (Ctrl+C to stop)", root.display());

    // Debounce: paths wait here until things go quiet. A set holds each path
    // once, so a file touched 10 times is handled once. BTreeSet keeps them
    // sorted, so output order is stable.
    let mut pending: BTreeSet<PathBuf> = BTreeSet::new();

    loop {
        if stop_rx.try_recv().is_ok() {
            process(&root, &mut pending, &mut history, &mut warned, show_diff);
            println!(
                "Recorded {} snapshots across {} files",
                history.snapshots.len(),
                history.files_with_snapshots()
            );
            println!("Stopping.");
            break;
        }

        // While nothing is pending, wake every 200ms (to check Ctrl+C).
        // Once something is pending, wait for 150ms of quiet.
        let wait = if pending.is_empty() {
            Duration::from_millis(200)
        } else {
            QUIET_PERIOD
        };

        // `match` on an enum: Rust makes us handle every case.
        match rx.recv_timeout(wait) {
            Ok(Ok(event)) => {
                for path in event.paths {
                    if let Ok(rel) = path.strip_prefix(&root)
                        && !is_ignored(rel)
                    {
                        pending.insert(rel.to_path_buf());
                    }
                }
            }
            Ok(Err(e)) => eprintln!("watch error: {e}"),
            // Quiet for the whole wait: time to handle the batch.
            Err(RecvTimeoutError::Timeout) => {
                process(&root, &mut pending, &mut history, &mut warned, show_diff);
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

// Handle one batch: read each path as it is NOW and let History decide
// whether anything really changed. We ignore what kind of event it was.
fn process(
    root: &Path,
    pending: &mut BTreeSet<PathBuf>,
    history: &mut History,
    warned: &mut HashSet<PathBuf>,
    show_diff: bool,
) {
    // `std::mem::take` empties `pending` and gives us its old contents.
    for rel in std::mem::take(pending) {
        let contents = match read_file(&root.join(&rel)) {
            Ok(ReadResult::Text(text)) => Some(text), // `text` is moved into the Option
            Ok(ReadResult::Missing) => None,
            Ok(ReadResult::Skip) => continue,
            Ok(ReadResult::TooBigOrBinary) => {
                warn_skipped(&rel, warned);
                continue;
            }
            Err(e) => {
                eprintln!("could not read {}: {e}", rel.display());
                continue;
            }
        };

        // `record` borrows `history` mutably for as long as the Snapshot it
        // returns is alive. We copy out the few small fields we need so that
        // borrow ends, and then we're free to borrow `history` again below.
        let Some((id, kind, time)) = history
            .record(&rel, contents)
            .map(|snap| (snap.id, snap.kind, snap.time))
        else {
            continue; // nothing really changed
        };

        // Two shared borrows (`&`) at once are fine; both just read.
        let new_text = history.get(id).and_then(|s| s.contents.as_deref());
        let old_text = history.before(id);
        // A missing side counts as an empty file.
        let d = diff_text(old_text.unwrap_or(""), new_text.unwrap_or(""));

        println!(
            "#{id} {} {} {} +{} -{}",
            time.format("%H:%M:%S"),
            kind.label(),
            rel.display(),
            d.added,
            d.removed
        );
        if show_diff {
            print_diff(&d);
        }
    }
}

fn print_diff(d: &diff::FileDiff) {
    let mut printed = 0;
    let mut total = 0; // every line we would print, so we can say how many were cut
    for hunk in &d.hunks {
        total += 1 + hunk.len(); // the header plus the lines
    }

    'hunks: for hunk in &d.hunks {
        // The header shows where the hunk starts in the old and new file.
        let old_start = hunk.iter().find_map(|l| l.old_no).unwrap_or(0);
        let new_start = hunk.iter().find_map(|l| l.new_no).unwrap_or(0);
        if printed == MAX_DIFF_LINES {
            break;
        }
        println!("{CYAN}@@ -{old_start},+{new_start} @@{RESET}");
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
