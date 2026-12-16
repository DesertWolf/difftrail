// The worker thread: it watches the folder, walks the baseline, debounces
// events and reads files. It never touches `History`. It only sends messages
// to the main thread, which is the one place snapshots get recorded.
//
// Why? In Rust every value has exactly one owner. If both threads needed
// History we'd have to wrap it in `Arc<Mutex<..>>` and lock it everywhere.
// Instead History lives on the main thread and the worker *sends* it plain
// data (Strings and paths) through a channel, so no locks are needed.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

use crate::debuglog;
use crate::rules::{self, Rules};

const MAX_FILE_SIZE: u64 = 1024 * 1024; // 1 MB
const QUIET_PERIOD: Duration = Duration::from_millis(150);
// How often the worker wakes up to check the stop flag.
const TICK: Duration = Duration::from_millis(50);

// Everything the worker can tell the main thread. Each message *owns* its data
// (PathBuf, String): sending moves it across the channel, with no copying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchMsg {
    BaselineFile(PathBuf, String),
    BaselineDone(usize),
    // The file as it is now: `None` means it no longer exists.
    Changed(PathBuf, Option<String>),
    // A binary or too-large file (sent once per path).
    Skipped(PathBuf),
    Error(String),
}

impl WatchMsg {
    // A short one-line description for the debug log (no file contents).
    pub fn describe(&self) -> String {
        match self {
            WatchMsg::BaselineFile(..) => "baseline file".to_string(),
            WatchMsg::BaselineDone(n) => format!("baseline done: {n} files"),
            WatchMsg::Changed(p, Some(t)) => format!("changed {} ({} bytes)", p.display(), t.len()),
            WatchMsg::Changed(p, None) => format!("gone {}", p.display()),
            WatchMsg::Skipped(p) => format!("skipped {}", p.display()),
            WatchMsg::Error(e) => format!("error: {e}"),
        }
    }
}

// Start the worker thread. Returns the receiving end of the channel and a
// handle we can `join` (wait for) at shutdown.
//
// `Arc<AtomicBool>` is the stop flag. A plain bool can't be shared between
// threads. `Arc` is a reference-counted pointer: cloning it gives a second
// owner of the same value, and the value lives until the last owner is gone.
// `AtomicBool` can be read and written by several threads without a lock.
pub fn spawn(
    root: PathBuf,
    stop: Arc<AtomicBool>,
) -> io::Result<(Receiver<WatchMsg>, JoinHandle<()>)> {
    // A channel is a one-way pipe: `tx` (Sender) goes to the worker, `rx`
    // (Receiver) stays with the caller.
    let (tx, rx) = mpsc::channel();
    // `move` makes the closure take ownership of `root`, `stop` and `tx`.
    // That is required: the new thread may outlive this function, so it can't
    // just borrow them.
    // The thread gets a name so the panic hook can tell it from "main".
    let handle = thread::Builder::new()
        .name("rewind-watcher".to_string())
        .spawn(move || {
            // `catch_unwind` turns a panic inside the worker into a value, so
            // a bug here shows up as a status-bar error instead of killing
            // the thread silently (or, worse, the whole screen).
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| run(&root, &stop, &tx)));
            let problem = match outcome {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e.to_string(),
                Err(payload) => format!("watcher crashed: {}", panic_text(payload.as_ref())),
            };
            let _ = tx.send(WatchMsg::Error(problem));
        })?;
    Ok((rx, handle))
}

// Pull the message out of a panic payload (it's either a &str or a String).
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

type BoxError = Box<dyn std::error::Error>;

fn run(root: &Path, stop: &AtomicBool, tx: &Sender<WatchMsg>) -> Result<(), BoxError> {
    // notify gets its own channel; we read from it here and debounce.
    let (ev_tx, ev_rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(ev_tx)?;
    // Start watching *before* the baseline walk so nothing is missed. Events
    // that arrive meanwhile wait in the channel, and a change that matches the
    // baseline is ignored by History anyway.
    watcher.watch(root, RecursiveMode::Recursive)?;

    let mut warned: HashSet<PathBuf> = HashSet::new();
    let count = baseline(root, tx, &mut warned, stop)?;
    tx.send(WatchMsg::BaselineDone(count))?;

    let mut debounce = Debounce::new(root);
    // `Ordering::Relaxed` is the simplest memory ordering; fine for a flag.
    while !stop.load(Ordering::Relaxed) {
        match ev_rx.recv_timeout(TICK) {
            Ok(Ok(event)) => debounce.add(&event),
            Ok(Err(e)) => tx.send(WatchMsg::Error(e.to_string()))?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if debounce.ready() {
            for rel in debounce.take() {
                read_and_send(root, rel, tx, &mut warned)?;
            }
        }
    }
    Ok(())
}

// What happened when we tried to read a file right now.
enum ReadResult {
    Text(String), // a normal text file
    Missing,      // the file doesn't exist (any more)
    Skip,         // a directory: nothing to do
    TooBigOrBinary,
}

fn read_and_send(
    root: &Path,
    rel: PathBuf,
    tx: &Sender<WatchMsg>,
    warned: &mut HashSet<PathBuf>,
) -> Result<(), BoxError> {
    // We ignore what kind of event it was and read the file as it is NOW.
    let msg = match read_file(&root.join(&rel)) {
        Ok(ReadResult::Text(text)) => WatchMsg::Changed(rel, Some(text)),
        Ok(ReadResult::Missing) => WatchMsg::Changed(rel, None),
        Ok(ReadResult::Skip) => return Ok(()),
        Ok(ReadResult::TooBigOrBinary) => {
            // `insert` is true only the first time, so we warn once per path.
            if !warned.insert(rel.clone()) {
                return Ok(());
            }
            WatchMsg::Skipped(rel)
        }
        // Unreadable (permissions, a path that makes no sense, ...): skip it,
        // and leave a note in the debug log.
        Err(e) => {
            debuglog::write(format!("cannot read {}: {e}", rel.display()));
            return Ok(());
        }
    };
    // If the receiver is gone the program is shutting down; `?` ends the thread.
    tx.send(msg)?;
    Ok(())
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

// Walk the project (honouring .gitignore and friends) and send every text
// file as a BaselineFile message. Returns how many were sent.
fn baseline(
    root: &Path,
    tx: &Sender<WatchMsg>,
    warned: &mut HashSet<PathBuf>,
    stop: &AtomicBool,
) -> Result<usize, BoxError> {
    let mut count = 0;
    // The walker calls our closure for each file, so we can't use `?` inside
    // it. We remember a send failure (the receiver is gone, meaning
    // shutdown) and report it afterwards.
    let mut send_failed = false;
    rules::walk_files(root, true, |path| {
        if send_failed || stop.load(Ordering::Relaxed) {
            return;
        }
        // A path we can't make relative to the root is odd: note it, skip it.
        let Ok(rel) = path.strip_prefix(root) else {
            debuglog::write(format!("baseline: odd path skipped: {}", path.display()));
            return;
        };
        let msg = match read_file(&path) {
            Ok(ReadResult::Text(text)) => {
                count += 1;
                WatchMsg::BaselineFile(rel.to_path_buf(), text)
            }
            Ok(ReadResult::TooBigOrBinary) if warned.insert(rel.to_path_buf()) => {
                WatchMsg::Skipped(rel.to_path_buf())
            }
            Ok(_) => return,
            Err(e) => {
                debuglog::write(format!("baseline: cannot read {}: {e}", path.display()));
                return;
            }
        };
        send_failed = tx.send(msg).is_err();
    });
    if send_failed {
        return Err("receiver closed".into());
    }
    Ok(count)
}

// Collects changed paths until things have been quiet for QUIET_PERIOD.
// A set holds each path once, so a file touched 10 times is read once.
// BTreeSet keeps the paths sorted, so message order is stable.
struct Debounce {
    root: PathBuf,
    rules: Rules,
    pending: BTreeSet<PathBuf>,
    last_event: Instant,
}

impl Debounce {
    fn new(root: &Path) -> Self {
        Debounce {
            root: root.to_path_buf(),
            rules: Rules::new(root, true),
            pending: BTreeSet::new(),
            last_event: Instant::now(),
        }
    }

    // Note the paths of one notify event that we care about.
    fn add(&mut self, event: &notify::Event) {
        for path in &event.paths {
            // A path outside the root (odd symlink, renamed parent): note it
            // in the debug log and move on. Never panic on a strange path.
            let Ok(rel) = path.strip_prefix(&self.root) else {
                debuglog::write(format!(
                    "event path outside root skipped: {}",
                    path.display()
                ));
                continue;
            };
            if rel.as_os_str().is_empty() || self.rules.is_ignored(rel) {
                continue;
            }
            self.pending.insert(rel.to_path_buf());
            self.last_event = Instant::now();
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

#[cfg(test)]
mod tests {
    use super::*;

    // Collect messages until `done` says stop or 5 seconds pass.
    fn collect(rx: &Receiver<WatchMsg>, done: impl Fn(&[WatchMsg]) -> bool) -> Vec<WatchMsg> {
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end && !done(&got) {
            if let Ok(msg) = rx.recv_timeout(Duration::from_millis(100)) {
                got.push(msg);
            }
        }
        got
    }

    #[test]
    fn a_panic_is_turned_into_text() {
        let caught = panic::catch_unwind(|| panic!("boom {}", 1)).unwrap_err();
        assert_eq!(panic_text(caught.as_ref()), "boom 1");
        let caught = panic::catch_unwind(|| panic!("plain")).unwrap_err();
        assert_eq!(panic_text(caught.as_ref()), "plain");
    }

    #[test]
    fn worker_sends_baseline_then_changes_and_stops() {
        let dir = std::env::temp_dir().join(format!("rewind-test-{}", std::process::id()));
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("old.txt"), "old\n").unwrap();
        fs::write(dir.join("bin.dat"), [0xff, 0xfe, 0x00]).unwrap();
        let root = dir.canonicalize().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let (rx, handle) = spawn(root.clone(), Arc::clone(&stop)).unwrap();

        let msgs = collect(&rx, |m| {
            m.iter().any(|x| matches!(x, WatchMsg::BaselineDone(_)))
        });
        assert!(msgs.contains(&WatchMsg::BaselineFile("old.txt".into(), "old\n".into())));
        assert!(msgs.contains(&WatchMsg::Skipped("bin.dat".into())));
        assert!(msgs.contains(&WatchMsg::BaselineDone(1)));

        fs::write(root.join("new.txt"), "hi\n").unwrap();
        fs::write(root.join(".git/ignored"), "x").unwrap();
        let msgs = collect(&rx, |m| {
            m.iter()
                .any(|x| matches!(x, WatchMsg::Changed(p, Some(_)) if p == Path::new("new.txt")))
        });
        assert!(msgs.contains(&WatchMsg::Changed("new.txt".into(), Some("hi\n".into()))));
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, WatchMsg::Changed(p, _) if p.starts_with(".git")))
        );

        stop.store(true, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(2);
        while !handle.is_finished() && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_finished(), "worker did not stop");
        let _ = fs::remove_dir_all(&dir);
    }
}
