// Rewind step 1: watch a folder and print every file change.
//
// Crates are Rust libraries. They are listed in Cargo.toml and pulled in with
// `use`. We use three:
//   - notify: tells us when files change
//   - ctrlc:  lets us react to Ctrl+C (default behaviour just kills the process)
//   - chrono: gives us the local time for HH:MM:SS (std only knows UTC)

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};

// Folders we never report. A `const` is a value fixed at compile time;
// `&[&str]` means "a borrowed list of string slices".
const IGNORED: &[&str] = &[".git", "target", "node_modules"];

// `Result<T, E>` is Rust's way of saying "this might fail". `Box<dyn Error>`
// means "any kind of error", which keeps this beginner-friendly.
// Returning `Ok(())` means "success, with nothing to return".
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `std::env::args()` is the list of command-line arguments; the first is the
    // program name, so `.nth(1)` is the first real one. It returns an `Option`:
    // `Some(value)` or `None`, and `match` handles both.
    let root: PathBuf = match std::env::args().nth(1) {
        Some(arg) => PathBuf::from(arg),
        None => PathBuf::from("."),
    };
    // The `?` at the end means: "if this failed, return the error from main
    // right now; otherwise give me the success value".
    // We canonicalize so paths are absolute and can be made relative later.
    let root = root.canonicalize()?;

    // A channel is a pipe between threads. notify watches on a background thread
    // and sends events into `tx`; our main loop reads them from `rx`.
    let (tx, rx) = mpsc::channel();

    // Ctrl+C handler: it sends a `Stop` message through a second channel so the
    // main loop can end normally (letting everything clean up).
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    })?;

    // The watcher calls this closure for every event, sending it into the channel.
    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    println!("Watching {} (Ctrl+C to stop)", root.display());

    // The event loop: repeat until told to stop.
    loop {
        // Did Ctrl+C happen? `try_recv` checks without waiting.
        if stop_rx.try_recv().is_ok() {
            println!("Stopping.");
            break;
        }
        // Wait up to 200ms for an event, so we re-check for Ctrl+C regularly.
        match rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(Ok(event)) => print_event(&root, &event),
            Ok(Err(e)) => eprintln!("watch error: {e}"), // notify reported a problem
            Err(mpsc::RecvTimeoutError::Timeout) => {}   // nothing happened; loop again
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

// `&` means we borrow the values instead of taking ownership of them.
fn print_event(root: &Path, event: &Event) {
    // `match` on an enum: Rust forces us to handle every case (or use `_`).
    let kind = match event.kind {
        EventKind::Create(_) => "created",
        EventKind::Remove(_) => "removed",
        EventKind::Modify(ModifyKind::Name(_)) => "renamed",
        EventKind::Modify(_) => "modified",
        _ => return, // access events, etc.: nothing to print
    };

    let time = chrono::Local::now().format("%H:%M:%S");

    for path in &event.paths {
        // `strip_prefix` removes the watched folder from the front of the path.
        // If it fails (shouldn't), we fall back to the full path.
        let rel = path.strip_prefix(root).unwrap_or(path);
        if is_ignored(rel) {
            continue;
        }
        println!("{time} {kind:<8} {}", rel.display());
    }
}

// True if any folder/file name in the path is in the ignore list.
fn is_ignored(rel: &Path) -> bool {
    rel.components()
        .any(|c| IGNORED.iter().any(|name| c.as_os_str() == *name))
}
