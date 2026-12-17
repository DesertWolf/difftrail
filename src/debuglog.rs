// A debug log that goes to a FILE (`--debug-log <file>`), never to the screen.
// While the full-screen UI is up, printing would corrupt the display, so any
// debugging output must come through here instead.
//
// `OnceLock` is a global that can be set once; `Mutex` lets the main thread
// and the worker thread both write to the same file safely, one at a time.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use std::fs::File;

static FILE: OnceLock<Mutex<File>> = OnceLock::new();

// Open (or create) the file in append mode. Later calls are ignored.
pub fn init(path: &Path) -> std::io::Result<()> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let _ = FILE.set(Mutex::new(file));
    write("--- difftrail started");
    Ok(())
}

// Append one line, with a timestamp. Does nothing if `init` wasn't called, so
// it's always safe to sprinkle through the code.
pub fn write(line: impl AsRef<str>) {
    let Some(file) = FILE.get() else { return };
    // A poisoned lock just means another thread panicked while logging; we
    // can still use the file.
    let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Local::now().format("%H:%M:%S%.3f");
    let _ = writeln!(file, "{now} {}", line.as_ref());
}
