// The worker thread: it watches the folder, walks the baseline, debounces
// events and reads files. It never touches `History`. It only sends messages
// to the main thread, which is the one place snapshots get recorded.
//
// Why? In Rust every value has exactly one owner. If both threads needed
// History we'd have to wrap it in `Arc<Mutex<..>>` and lock it everywhere.
// Instead History lives on the main thread and the worker *sends* it plain
// data (Strings and paths) through a channel, so no locks are needed.

use std::collections::{BTreeSet, HashMap, HashSet};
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
use crate::git::{Baseline, Repo};
use crate::rules::{self, Rules};
use crate::snapshot::BaselineSource;
use crate::store::hash_text;

const MAX_FILE_SIZE: u64 = 1024 * 1024; // 1 MB
const QUIET_PERIOD: Duration = Duration::from_millis(150);
// How often the worker wakes up to check the stop flag.
const TICK: Duration = Duration::from_millis(50);

// Everything the worker can tell the main thread. Each message *owns* its data
// (PathBuf, String): sending moves it across the channel, with no copying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchMsg {
    // A file as it was on disk when difftrail started.
    StartFile(PathBuf, String),
    // A file as it was in the git baseline (HEAD). Only sent in git mode.
    BaselineFile(PathBuf, String),
    // Everything is loaded. `files` counts the start files; `note` explains a
    // fallback (e.g. git wasn't found) for the status bar.
    BaselineDone {
        files: usize,
        source: BaselineSource,
        note: Option<String>,
    },
    // The file as it is now: `None` means it no longer exists.
    Changed(PathBuf, Option<String>),
    // Like `Changed`, but found by comparing the disk with a saved session
    // when it was reopened: the edit happened while difftrail was closed.
    OfflineChanged(PathBuf, Option<String>),
    // The comparison with the saved session is finished.
    CaughtUp {
        changed: usize,
    },
    // A binary or too-large file (sent once per path).
    Skipped(PathBuf),
    Error(String),
}

impl WatchMsg {
    // A short one-line description for the debug log (no file contents).
    pub fn describe(&self) -> String {
        match self {
            WatchMsg::StartFile(..) => "start file".to_string(),
            WatchMsg::BaselineFile(..) => "baseline file".to_string(),
            WatchMsg::BaselineDone {
                files,
                source,
                note,
            } => format!("baseline done: {files} files, {source:?}, note {note:?}"),
            WatchMsg::Changed(p, Some(t)) => format!("changed {} ({} bytes)", p.display(), t.len()),
            WatchMsg::Changed(p, None) => format!("gone {}", p.display()),
            WatchMsg::OfflineChanged(p, text) => {
                format!(
                    "offline change {} (exists: {})",
                    p.display(),
                    text.is_some()
                )
            }
            WatchMsg::CaughtUp { changed } => format!("caught up: {changed} offline changes"),
            WatchMsg::Skipped(p) => format!("skipped {}", p.display()),
            WatchMsg::Error(e) => format!("error: {e}"),
        }
    }
}

// How the worker begins.
pub enum Startup {
    // A new session: read every file (and HEAD, in git mode) as the baseline.
    Fresh(Baseline),
    // Resuming a saved session. History already holds the old files, so
    // instead of a baseline the worker only checks what changed since.
    // `known` maps each file the session has to the hash of its latest text.
    Resume { known: HashMap<PathBuf, String> },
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
    startup: Startup,
) -> io::Result<(Receiver<WatchMsg>, JoinHandle<()>)> {
    // A channel is a one-way pipe: `tx` (Sender) goes to the worker, `rx`
    // (Receiver) stays with the caller.
    let (tx, rx) = mpsc::channel();
    // `move` makes the closure take ownership of `root`, `stop` and `tx`.
    // That is required: the new thread may outlive this function, so it can't
    // just borrow them.
    // The thread gets a name so the panic hook can tell it from "main".
    let handle = thread::Builder::new()
        .name("difftrail-watcher".to_string())
        .spawn(move || {
            // `catch_unwind` turns a panic inside the worker into a value, so
            // a bug here shows up as a status-bar error instead of killing
            // the thread silently (or, worse, the whole screen).
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| run(&root, &stop, &tx, startup)));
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

fn run(
    root: &Path,
    stop: &AtomicBool,
    tx: &Sender<WatchMsg>,
    startup: Startup,
) -> Result<(), BoxError> {
    // notify gets its own channel; we read from it here and debounce.
    let (ev_tx, ev_rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(ev_tx)?;
    // Start watching *before* the baseline walk so nothing is missed. Events
    // that arrive meanwhile wait in the channel, and a change that matches the
    // baseline is ignored by History anyway.
    watcher.watch(root, RecursiveMode::Recursive)?;

    let mut warned: HashSet<PathBuf> = HashSet::new();
    match startup {
        Startup::Fresh(baseline) => {
            let files = start_files(root, tx, &mut warned, stop)?;
            // Then, in git mode, what HEAD had. Either way we say when we're done.
            let (source, note) = match baseline {
                Baseline::Start { note } => (BaselineSource::Start, note),
                Baseline::Git(repo) => load_git_baseline(root, &repo, tx, stop),
            };
            tx.send(WatchMsg::BaselineDone {
                files,
                source,
                note,
            })?;
        }
        Startup::Resume { known } => catch_up(root, &known, tx, &mut warned, stop)?,
    }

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

// Compare the disk with what a saved session ended with. Every difference is
// sent as an `OfflineChanged`: edits made while difftrail was not running.
fn catch_up(
    root: &Path,
    known: &HashMap<PathBuf, String>,
    tx: &Sender<WatchMsg>,
    warned: &mut HashSet<PathBuf>,
    stop: &AtomicBool,
) -> Result<(), BoxError> {
    // Cheap check first: only files whose hash differs are sent at all.
    let differs = |rel: &Path, text: &str| known.get(rel).is_none_or(|h| *h != hash_text(text));
    let mut changes: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    // 1. Every file on disk now (new files and modified ones).
    rules::walk_files(root, true, |path| {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            return;
        };
        seen.insert(rel.to_path_buf());
        match read_file(&path) {
            Ok(ReadResult::Text(text)) if differs(rel, &text) => {
                changes.push((rel.to_path_buf(), Some(text)));
            }
            Ok(ReadResult::TooBigOrBinary) if warned.insert(rel.to_path_buf()) => {
                let _ = tx.send(WatchMsg::Skipped(rel.to_path_buf()));
            }
            Ok(_) => {}
            Err(e) => debuglog::write(format!("catch-up: cannot read {}: {e}", path.display())),
        }
    });

    // 2. Files the session had that the walk didn't see: deleted, or just
    // ignored by the rules now. Look at the disk to tell which.
    for rel in known.keys().filter(|rel| !seen.contains(*rel)) {
        match read_file(&root.join(rel)) {
            Ok(ReadResult::Missing | ReadResult::Skip) => changes.push((rel.clone(), None)),
            Ok(ReadResult::Text(text)) if differs(rel, &text) => {
                changes.push((rel.clone(), Some(text)));
            }
            _ => {}
        }
    }

    // Sorted, so the order of the snapshots doesn't depend on the walk.
    changes.sort();
    let count = changes.len();
    for (rel, text) in changes {
        tx.send(WatchMsg::OfflineChanged(rel, text))?;
    }
    tx.send(WatchMsg::CaughtUp { changed: count })?;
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

// Load the files of the git baseline (HEAD) and send them as BaselineFile
// messages. If anything goes wrong we fall back to the start baseline, with a
// note for the status bar, rather than failing.
fn load_git_baseline(
    root: &Path,
    repo: &Repo,
    tx: &Sender<WatchMsg>,
    stop: &AtomicBool,
) -> (BaselineSource, Option<String>) {
    debuglog::write(format!(
        "git baseline: repo {}, HEAD {}, watching {}",
        repo.toplevel.display(),
        repo.head,
        root.display()
    ));
    // Files difftrail ignores (.gitignore, temp names...) must be left out of
    // HEAD too, or they would look like "deleted from disk".
    let mut rules = Rules::new(root, true);
    let result = repo.load_head(
        root,
        |rel| rules.is_ignored(rel),
        stop,
        |path, text| tx.send(WatchMsg::BaselineFile(path, text)).is_ok(),
    );
    match result {
        Ok(n) => {
            debuglog::write(format!("git baseline: {n} files from HEAD"));
            (
                BaselineSource::Git {
                    head: repo.head.clone(),
                },
                None,
            )
        }
        Err(e) => (
            BaselineSource::Start,
            Some(format!("git baseline failed ({e}): using start baseline")),
        ),
    }
}

// Walk the project (honouring .gitignore and friends) and send every text
// file as a StartFile message. Returns how many were sent.
fn start_files(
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
            debuglog::write(format!("start: odd path skipped: {}", path.display()));
            return;
        };
        let msg = match read_file(&path) {
            Ok(ReadResult::Text(text)) => {
                count += 1;
                WatchMsg::StartFile(rel.to_path_buf(), text)
            }
            Ok(ReadResult::TooBigOrBinary) if warned.insert(rel.to_path_buf()) => {
                WatchMsg::Skipped(rel.to_path_buf())
            }
            Ok(_) => return,
            Err(e) => {
                debuglog::write(format!("start: cannot read {}: {e}", path.display()));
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
        // On Linux, notify also reports files being opened or closed
        // ("access" events). Those aren't changes. Worse, reading a
        // .gitignore below (to check a path) opens it, which reports an
        // access event for .gitignore, which makes us read it again... so a
        // project with a .gitignore never went quiet and nothing was
        // recorded. Writes still arrive as "modify" events.
        if matches!(event.kind, notify::EventKind::Access(_)) {
            return;
        }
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
    fn opening_a_file_is_not_a_change() {
        use notify::event::{AccessKind, AccessMode, CreateKind, EventKind};
        let dir = std::env::temp_dir().join(format!("difftrail-access-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".gitignore"), "build/\n").unwrap();
        let mut debounce = Debounce::new(&dir);

        let opened = notify::Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any)))
            .add_path(dir.join(".gitignore"));
        debounce.add(&opened);
        assert!(debounce.pending.is_empty());

        let created =
            notify::Event::new(EventKind::Create(CreateKind::File)).add_path(dir.join("a.txt"));
        debounce.add(&created);
        assert_eq!(
            debounce.take().into_iter().collect::<Vec<_>>(),
            [PathBuf::from("a.txt")]
        );
        let _ = fs::remove_dir_all(&dir);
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
        let dir = std::env::temp_dir().join(format!("difftrail-test-{}", std::process::id()));
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("old.txt"), "old\n").unwrap();
        fs::write(dir.join("bin.dat"), [0xff, 0xfe, 0x00]).unwrap();
        let root = dunce::canonicalize(&dir).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let (rx, handle) = spawn(
            root.clone(),
            Arc::clone(&stop),
            Startup::Fresh(Baseline::Start { note: None }),
        )
        .unwrap();

        let msgs = collect(&rx, |m| {
            m.iter().any(|x| matches!(x, WatchMsg::BaselineDone { .. }))
        });
        assert!(msgs.contains(&WatchMsg::StartFile("old.txt".into(), "old\n".into())));
        assert!(msgs.contains(&WatchMsg::Skipped("bin.dat".into())));
        assert!(msgs.contains(&WatchMsg::BaselineDone {
            files: 1,
            source: BaselineSource::Start,
            note: None
        }));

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

    // ---- git baseline, end to end: real worker, real temp repositories ----

    use crate::app::{App, CompareMode};
    use crate::git::Git;
    use crate::git::tests::{git, need_git, repo_with_files};
    use crate::snapshot::ChangeKind;

    // Run the worker with a git baseline on `root`, feed every message up to
    // BaselineDone into an App, and return it (worker still running).
    fn app_after_baseline(
        root: &Path,
        baseline: Baseline,
    ) -> (App, Receiver<WatchMsg>, Arc<AtomicBool>, JoinHandle<()>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (rx, handle) = spawn(
            root.to_path_buf(),
            Arc::clone(&stop),
            Startup::Fresh(baseline),
        )
        .unwrap();
        let mut app = App::loading(root.to_path_buf());
        let end = Instant::now() + Duration::from_secs(10);
        while !app.baseline_done && Instant::now() < end {
            if let Ok(msg) = rx.recv_timeout(Duration::from_millis(100)) {
                app.apply(msg);
            }
        }
        assert!(app.baseline_done, "baseline never finished");
        (app, rx, stop, handle)
    }

    fn stop_worker(stop: Arc<AtomicBool>, handle: JoinHandle<()>) {
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    fn rows(app: &App) -> Vec<(String, usize, usize, bool)> {
        app.files()
            .iter()
            .map(|f| {
                (
                    // `/` between folders on every system, so the expected
                    // names below read the same on Windows.
                    f.path.to_string_lossy().replace('\\', "/"),
                    f.added,
                    f.removed,
                    f.pre_existing,
                )
            })
            .collect()
    }

    #[test]
    fn git_baseline_finds_modified_deleted_and_untracked_files_at_launch() {
        need_git!();
        let dir = repo_with_files(
            "e2e",
            &[
                (".gitignore", "ignored.log\n"),
                ("a.txt", "committed\n"),
                ("b.txt", "tracked, then deleted\n"),
                ("my file.txt", "with spaces\n"),
                ("same.txt", "unchanged\n"),
                ("sub/c.txt", "nested\n"),
            ],
        );
        // The state at launch: uncommitted work.
        fs::write(dir.join("a.txt"), "edited before launch\n").unwrap(); // modified
        fs::remove_file(dir.join("b.txt")).unwrap(); // deleted from disk
        fs::write(dir.join("my file.txt"), "with spaces\nand an edit\n").unwrap();
        fs::write(dir.join("new.txt"), "brand new\n").unwrap(); // untracked
        fs::write(dir.join("ignored.log"), "noise\n").unwrap(); // untracked + ignored

        let repo = Git::system().discover(&dir).unwrap();
        let head = repo.head.clone();
        let (mut app, _rx, stop, handle) = app_after_baseline(&dir, Baseline::Git(repo));

        assert_eq!(app.history.baseline_label(), format!("HEAD {head}"));
        assert!(app.notice.is_none());
        assert!(app.history.snapshots.is_empty());

        // Session mode lists exactly the pre-existing changes, with totals
        // against HEAD, before a single snapshot exists.
        app.mode = CompareMode::Session;
        assert_eq!(
            rows(&app),
            [
                ("a.txt".to_string(), 1, 1, true),
                ("b.txt".to_string(), 0, 1, true),
                ("my file.txt".to_string(), 1, 0, true),
                ("new.txt".to_string(), 1, 0, true),
            ]
        );
        let kind_of = |app: &mut App, name: &str| {
            let i = rows(app).iter().position(|r| r.0 == name).unwrap();
            app.selected = i;
            app.current_diff().unwrap().kind
        };
        assert_eq!(kind_of(&mut app, "a.txt"), ChangeKind::Modified);
        assert_eq!(kind_of(&mut app, "b.txt"), ChangeKind::Deleted);
        assert_eq!(kind_of(&mut app, "new.txt"), ChangeKind::Created); // untracked
        assert_eq!(kind_of(&mut app, "my file.txt"), ChangeKind::Modified);

        // Step mode is unchanged: nothing has happened yet.
        app.mode = CompareMode::Step;
        assert!(app.files().is_empty());

        // Now the "AI" edits a.txt again: it gets a snapshot (diffed against
        // the launch state, not HEAD) and loses its pre-existing marker.
        fs::write(dir.join("a.txt"), "edited before launch\nand now again\n").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while app.history.snapshots.is_empty() && Instant::now() < end {
            if let Ok(msg) = _rx.recv_timeout(Duration::from_millis(100)) {
                app.apply(msg);
            }
        }
        assert_eq!(app.history.snapshots.len(), 1);
        app.selected = 0;
        assert_eq!(app.current_diff().unwrap().diff.added, 1); // step: one new line
        app.mode = CompareMode::Session;
        let r = rows(&app);
        assert_eq!(r[0], ("a.txt".to_string(), 2, 1, false)); // vs HEAD: +2 -1
        assert!(r[1..].iter().all(|row| row.3)); // the rest still pre-existing

        stop_worker(stop, handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watched_subfolder_only_sees_its_own_files() {
        need_git!();
        let dir = repo_with_files(
            "e2e-sub",
            &[
                ("top.txt", "top\n"),
                ("sub/a.txt", "a\n"),
                ("sub/deep/b.txt", "b\n"),
            ],
        );
        let sub = dir.join("sub");
        fs::write(sub.join("a.txt"), "a, edited\n").unwrap();
        fs::write(
            dir.join("top.txt"),
            "top, edited (outside the watch root)\n",
        )
        .unwrap();
        fs::write(sub.join("deep/untracked.txt"), "u\n").unwrap();

        let repo = Git::system().discover(&sub).unwrap();
        let (mut app, _rx, stop, handle) = app_after_baseline(&sub, Baseline::Git(repo));
        app.mode = CompareMode::Session;
        let names: Vec<String> = rows(&app).into_iter().map(|r| r.0).collect();
        // Paths are relative to the watched folder; top.txt is not here.
        assert_eq!(names, ["a.txt", "deep/untracked.txt"]);
        stop_worker(stop, handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_rewind_ignores_are_not_reported_as_deleted() {
        need_git!();
        // `build/out.txt` is tracked, but the project's .gitignore ignores
        // build/, so difftrail never sees it on disk: it must not show up as
        // "deleted" just because HEAD has it.
        let dir = repo_with_files(
            "e2e-ignored",
            &[
                ("keep.txt", "k\n"),
                ("scratch.tmp", "t\n"),
                ("x.swp", "s\n"),
            ],
        );
        fs::write(dir.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(dir.join("build")).unwrap();
        fs::write(dir.join("build/out.txt"), "o\n").unwrap();
        git(&dir, &["add", "-f", "-A"]);
        git(&dir, &["commit", "-q", "-m", "tracked ignored files"]);
        // The temp-named files stay on disk; difftrail skips them on both sides.

        let repo = Git::system().discover(&dir).unwrap();
        let (mut app, _rx, stop, handle) = app_after_baseline(&dir, Baseline::Git(repo));
        app.mode = CompareMode::Session;
        assert_eq!(rows(&app), Vec::<(String, usize, usize, bool)>::new());
        stop_worker(stop, handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_start_baseline_note_reaches_the_app() {
        let dir = std::env::temp_dir().join(format!("difftrail-note-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "a\n").unwrap();
        let root = dunce::canonicalize(&dir).unwrap();
        let (app, _rx, stop, handle) = app_after_baseline(
            &root,
            Baseline::Start {
                note: Some("no commits yet: using start baseline".into()),
            },
        );
        assert_eq!(app.history.baseline_label(), "start");
        assert!(app.notice.as_ref().unwrap().text.contains("no commits yet"));
        assert!(app.history.launch_changes().is_empty());
        stop_worker(stop, handle);
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- resuming a saved session ----

    fn hashes(files: &[(&str, &str)]) -> HashMap<PathBuf, String> {
        files
            .iter()
            .map(|(p, t)| (PathBuf::from(p), hash_text(t)))
            .collect()
    }

    #[test]
    fn resume_reports_only_what_changed_while_closed() {
        let root = crate::git::tests::temp("watcher-resume");
        fs::write(root.join("same.txt"), "same\n").unwrap();
        fs::write(root.join("edited.txt"), "NEW\n").unwrap();
        fs::write(root.join("brand-new.txt"), "hi\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(root.join("ignored.log"), "still here\n").unwrap();
        // What the saved session ended with:
        let mut known = hashes(&[
            ("same.txt", "same\n"),
            ("edited.txt", "OLD\n"),
            ("deleted.txt", "bye\n"),
            ("ignored.log", "still here\n"),
            (".gitignore", "ignored.log\n"),
        ]);
        // An ignored file that is gone must still count as deleted.
        known.insert("ignored-and-gone.log".into(), hash_text("x"));

        let stop = Arc::new(AtomicBool::new(false));
        let (rx, handle) =
            spawn(root.clone(), Arc::clone(&stop), Startup::Resume { known }).unwrap();
        let msgs = collect(&rx, |m| {
            m.iter().any(|x| matches!(x, WatchMsg::CaughtUp { .. }))
        });
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        let offline: Vec<&WatchMsg> = msgs
            .iter()
            .filter(|m| matches!(m, WatchMsg::OfflineChanged(..)))
            .collect();
        // Sorted by path, and nothing for the unchanged or the still-present ignored file.
        assert_eq!(
            offline,
            [
                &WatchMsg::OfflineChanged("brand-new.txt".into(), Some("hi\n".into())),
                &WatchMsg::OfflineChanged("deleted.txt".into(), None),
                &WatchMsg::OfflineChanged("edited.txt".into(), Some("NEW\n".into())),
                &WatchMsg::OfflineChanged("ignored-and-gone.log".into(), None),
            ]
        );
        assert!(msgs.contains(&WatchMsg::CaughtUp { changed: 4 }));
        // A resumed worker sends no baseline at all.
        assert!(!msgs.iter().any(|m| matches!(
            m,
            WatchMsg::StartFile(..) | WatchMsg::BaselineFile(..) | WatchMsg::BaselineDone { .. }
        )));
    }

    #[test]
    fn after_catching_up_the_worker_keeps_watching() {
        let root = crate::git::tests::temp("watcher-resume-live");
        fs::write(root.join("a.txt"), "one\n").unwrap();
        let known = hashes(&[("a.txt", "one\n")]);
        let stop = Arc::new(AtomicBool::new(false));
        let (rx, handle) =
            spawn(root.clone(), Arc::clone(&stop), Startup::Resume { known }).unwrap();
        let msgs = collect(&rx, |m| {
            m.iter()
                .any(|x| matches!(x, WatchMsg::CaughtUp { changed: 0 }))
        });
        assert!(msgs.contains(&WatchMsg::CaughtUp { changed: 0 }));
        fs::write(root.join("a.txt"), "two\n").unwrap();
        let msgs = collect(&rx, |m| {
            m.iter().any(|x| matches!(x, WatchMsg::Changed(..)))
        });
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert!(msgs.contains(&WatchMsg::Changed("a.txt".into(), Some("two\n".into()))));
    }
}
