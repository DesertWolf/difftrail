// Saving history to disk, so it survives a restart.
//
// Everything lives in a `.difftrail/` folder inside the watched folder:
//
//   .difftrail/
//     objects/ab/cdef...          one file per distinct file CONTENT
//     sessions/20260102-101500/
//       meta.json                 root, baseline, turn gap, version numbers
//       start.jsonl               one line per file: its path and hash
//       baseline.jsonl            same, for the baseline (left out if equal to start)
//       snapshots.jsonl           one line per snapshot, appended as it happens
//       marks.jsonl               review marks added / taken away (see review.rs)
//
// The crates used here:
//   - serde:      turns our structs into text and back. We only write
//                 `#[derive(Serialize, Deserialize)]` and the compiler
//                 generates the conversion code.
//   - serde_json: the JSON text format for serde. One JSON object per line is
//                 called "JSON Lines" (.jsonl): easy to read, easy to append to,
//                 and a crash can only damage the last line.
//   - zstd:       compression. Source code shrinks to a quarter or less.
//   - blake3:     a fast hash function. A hash is a short fingerprint of some
//                 data: the same data always gives the same fingerprint, and
//                 different data (practically) never does.
//
// CONTENT-ADDRESSED STORAGE. A file's contents are stored under the hash of
// those contents (the name `objects/ab/cdef...` IS the hash). So the name
// says what is inside. Saving the same text twice computes the same hash,
// finds the file already there, and writes nothing: identical contents are
// stored once, even across sessions. A snapshot line only needs to remember
// the hash. A deleted file has `"hash": null`.
//
// WRITING happens on its own thread (`Saver`), fed by a channel, so the
// screen never waits for the disk. LOADING happens once at startup.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::debuglog;
use crate::git::{Baseline, BaselineMode, Git};
use crate::review::{MarkEvent, Reviews};
use crate::snapshot::{BaselineSource, ChangeKind, History, Snapshot};
use crate::watcher::WatchMsg;

pub const DIR_NAME: &str = ".difftrail";

// Where history was saved before the app was renamed from Rewind.
const OLD_DIR_NAME: &str = ".rewind";
const OLD_IGNORE_FILE: &str = ".rewindignore";

// Bring a project over from the old name: if it has a `.rewind/` folder and
// no `.difftrail/` yet, rename the folder so its sessions open as before.
// A `.rewindignore` is the user's own file, so we only point it out.
fn migrate_old_name(root: &Path, notes: &mut Vec<String>) {
    let old = root.join(OLD_DIR_NAME);
    let new = root.join(DIR_NAME);
    if old.is_dir() && !new.exists() {
        match fs::rename(&old, &new) {
            Ok(()) => notes.push(format!(
                "moved {OLD_DIR_NAME}/ to {DIR_NAME}/ (Rewind is now difftrail)"
            )),
            Err(e) => notes.push(format!(
                "could not move {OLD_DIR_NAME}/ to {DIR_NAME}/: {e}"
            )),
        }
    }
    if root.join(OLD_IGNORE_FILE).is_file()
        && !root.join(crate::rules::PROJECT_IGNORE_FILE).exists()
    {
        notes.push(format!(
            "found {OLD_IGNORE_FILE}: rename it to {} so it is used",
            crate::rules::PROJECT_IGNORE_FILE
        ));
    }
}

// The version of the FILE FORMAT (not of the program). Whenever a later
// difftrail changes what the files look like in a way old code can't read, this
// number goes up. It is written into every meta.json. When loading we compare:
// a session with a bigger number was made by a newer difftrail, so we don't
// guess at its contents, we leave it alone and start a new session.
pub const FORMAT_VERSION: u32 = 1;

// ---- what is written in the files ----

// meta.json. `Option` fields are `null` in the JSON when `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub format_version: u32,
    // Which version of the app saved it. Sessions saved before the rename
    // (when the app was called Rewind) call this `rewind_version`.
    #[serde(alias = "rewind_version")]
    pub app_version: String,
    pub root: PathBuf,
    pub created: String, // RFC 3339 time, e.g. 2026-01-02T10:15:00+01:00
    pub turn_gap_secs: f64,
    // "start" or "git"; `None` until the baseline has been fully saved. A
    // session without it was cut short during startup and can't be resumed.
    pub baseline: Option<String>,
    pub head: Option<String>, // the short HEAD hash, in git mode
}

impl Meta {
    pub fn new(root: &Path, turn_gap: Duration) -> Meta {
        Meta {
            format_version: FORMAT_VERSION,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            root: root.to_path_buf(),
            created: Local::now().to_rfc3339(),
            turn_gap_secs: turn_gap.as_secs_f64(),
            baseline: None,
            head: None,
        }
    }

    pub fn turn_gap(&self) -> Duration {
        Duration::try_from_secs_f64(self.turn_gap_secs).unwrap_or(crate::turns::DEFAULT_GAP)
    }

    pub fn source(&self) -> BaselineSource {
        match (self.baseline.as_deref(), &self.head) {
            (Some("git"), Some(head)) => BaselineSource::Git { head: head.clone() },
            _ => BaselineSource::Start,
        }
    }
}

// One line of start.jsonl / baseline.jsonl.
#[derive(Serialize, Deserialize)]
struct FileRecord {
    path: PathBuf,
    hash: String,
}

// One line of snapshots.jsonl.
#[derive(Serialize, Deserialize)]
struct SnapshotRecord {
    id: usize,
    time: String,
    path: PathBuf,
    kind: ChangeKind,
    hash: Option<String>,
    // `default`: an older file without this field reads as `false`.
    #[serde(default)]
    offline: bool,
    // Which snapshot this was restored from (`r`), if any. `default`: an
    // older file without this field reads as `None`. `skip_serializing_if`
    // leaves it out of ordinary lines entirely, so old sessions keep reading
    // the same way forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored_from: Option<usize>,
}

// Used only to find which objects some file refers to. Fields we don't list
// are ignored while reading, so this one struct can read every kind of line.
#[derive(Deserialize)]
struct HashOnly {
    hash: Option<String>,
}

// ---- hashing and objects ----

// The fingerprint of a text, as 64 hex digits.
pub fn hash_text(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

// A hash read from a file is untrusted: it becomes part of a path, so only
// exactly 64 lowercase hex digits are accepted (no `..`, no `/`).
fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// Write a file so that nobody ever sees it half-written: write a temporary
// file next to it, then `rename` (which replaces the target in one step).
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

// The `.difftrail/` folder of one watched folder.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(root: &Path) -> Store {
        Store {
            dir: root.join(DIR_NAME),
        }
    }

    fn sessions_dir(&self) -> PathBuf {
        self.dir.join("sessions")
    }

    fn session_dir(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(name)
    }

    // objects/ab/cdef...: the first two digits pick a sub-folder, so no
    // single folder ends up with tens of thousands of files.
    fn object_path(&self, hash: &str) -> PathBuf {
        self.dir.join("objects").join(&hash[..2]).join(&hash[2..])
    }

    // Save a text. Returns its hash and how many bytes were really written
    // (0 if an identical text was already stored: that is the dedup).
    pub fn put_object(&self, text: &str) -> io::Result<(String, u64)> {
        let hash = hash_text(text);
        let path = self.object_path(&hash);
        if path.exists() {
            return Ok((hash, 0));
        }
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        // Level 3 is zstd's default: fast, and already a good ratio.
        let packed = zstd::encode_all(text.as_bytes(), 3)?;
        write_atomic(&path, &packed)?;
        Ok((hash, packed.len() as u64))
    }

    pub fn get_object(&self, hash: &str) -> io::Result<String> {
        if !valid_hash(hash) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("not a valid object hash: {hash:?}"),
            ));
        }
        let packed = fs::read(self.object_path(hash))?;
        let bytes = zstd::decode_all(packed.as_slice())?;
        let text =
            String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // The name must match the contents, or the file is damaged.
        if hash_text(&text) != hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {hash} is damaged"),
            ));
        }
        Ok(text)
    }

    // Session names sort by time, so sorted = oldest first.
    pub fn session_names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.sessions_dir())
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().is_dir())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    // Total size of everything under .difftrail/, in bytes.
    pub fn size(&self) -> u64 {
        dir_size(&self.dir)
    }

    // ---- loading ----

    // The newest session that can be resumed, plus a note for each newer one
    // that had to be skipped (damaged, or from a newer difftrail).
    pub fn load_latest(&self) -> (Option<Loaded>, Vec<String>) {
        let mut notes = Vec::new();
        for name in self.session_names().into_iter().rev() {
            match self.load_session(&name) {
                Ok(loaded) => return (Some(loaded), notes),
                Err(LoadError::Incomplete) => {
                    debuglog::write(format!("session {name} was never completed: skipped"));
                }
                Err(e) => notes.push(format!("session {name} skipped: {e}")),
            }
        }
        (None, notes)
    }

    pub fn load_session(&self, name: &str) -> Result<Loaded, LoadError> {
        let dir = self.session_dir(name);

        // 1. meta.json. Read it as loose JSON first: the version number must
        // be checked BEFORE trying to understand the rest, because a newer
        // format may have fields we don't know.
        let raw = fs::read(dir.join("meta.json")).map_err(LoadError::damaged)?;
        let value: serde_json::Value = serde_json::from_slice(&raw).map_err(LoadError::damaged)?;
        let version = value
            .get("format_version")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| LoadError::Damaged("meta.json has no format_version".into()))?;
        if version > u64::from(FORMAT_VERSION) {
            return Err(LoadError::Newer(version));
        }
        let meta: Meta = serde_json::from_value(value).map_err(LoadError::damaged)?;
        if meta.baseline.is_none() {
            return Err(LoadError::Incomplete);
        }

        // 2. start and baseline: these were completed before the session was
        // marked ready, so any problem here means real damage.
        let start = self.read_files(&dir.join("start.jsonl"))?;
        let baseline_path = dir.join("baseline.jsonl");
        let baseline = if baseline_path.exists() {
            self.read_files(&baseline_path)?
        } else {
            start.clone() // left out because it is identical
        };

        // 3. snapshots: the one file that grows while running, so the one a
        // crash can cut short. Keep every good line up to the first bad one.
        let path = dir.join("snapshots.jsonl");
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(LoadError::damaged(e)),
        };
        let mut notes = Vec::new();
        let mut snapshots: Vec<Snapshot> = Vec::new();
        let mut good: Vec<&[u8]> = Vec::new();
        let mut dropped = 0;
        // `split` on newline bytes; empty pieces (the end, blank lines) are skipped.
        let lines: Vec<&[u8]> = bytes
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .collect();
        for (i, line) in lines.iter().enumerate() {
            match self.read_snapshot(line, snapshots.len() + 1) {
                Ok(snap) => {
                    snapshots.push(snap);
                    good.push(line);
                }
                Err(why) => {
                    dropped = lines.len() - i;
                    debuglog::write(format!("snapshots.jsonl line {}: {why}", i + 1));
                    break;
                }
            }
        }
        if dropped > 0 {
            notes.push(format!(
                "history: skipped {} damaged at the end of snapshots.jsonl (crash?)",
                crate::plural::count(dropped, "line")
            ));
        }
        // Appending after a damaged or unterminated last line would glue the
        // next snapshot onto it. So write the good lines back first.
        let ends_cleanly = bytes.is_empty() || bytes.last() == Some(&b'\n');
        if dropped > 0 || !ends_cleanly {
            let mut fixed = Vec::new();
            for line in &good {
                fixed.extend_from_slice(line);
                fixed.push(b'\n');
            }
            write_atomic(&path, &fixed).map_err(LoadError::damaged)?;
        }

        // 4. review marks: like snapshots, keep the good lines.
        let marks = self.read_marks(&dir.join("marks.jsonl"), &mut notes)?;

        Ok(Loaded {
            name: name.to_string(),
            source: meta.source(),
            meta,
            start,
            baseline,
            snapshots,
            marks,
            notes,
        })
    }

    // marks.jsonl, if there is one (sessions from before v0.2 have none).
    // A damaged line is skipped, and the file is rewritten without it so new
    // marks can be appended safely.
    fn read_marks(
        &self,
        path: &Path,
        notes: &mut Vec<String>,
    ) -> Result<Vec<MarkEvent>, LoadError> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(LoadError::damaged(e)),
        };
        let mut marks = Vec::new();
        let mut fixed = Vec::new();
        let mut dropped = 0;
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            match serde_json::from_slice::<MarkEvent>(line) {
                Ok(event) => {
                    marks.push(event);
                    fixed.extend_from_slice(line);
                    fixed.push(b'\n');
                }
                Err(e) => {
                    dropped += 1;
                    debuglog::write(format!("marks.jsonl: {e}"));
                }
            }
        }
        if dropped > 0 {
            notes.push(format!(
                "history: skipped {} in marks.jsonl",
                crate::plural::count(dropped, "damaged line")
            ));
        }
        if fixed != bytes {
            write_atomic(path, &fixed).map_err(LoadError::damaged)?;
        }
        Ok(marks)
    }

    fn read_files(&self, path: &Path) -> Result<HashMap<PathBuf, String>, LoadError> {
        let bytes = fs::read(path).map_err(LoadError::damaged)?;
        let mut files = HashMap::new();
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let rec: FileRecord = serde_json::from_slice(line).map_err(LoadError::damaged)?;
            let text = self.get_object(&rec.hash).map_err(LoadError::damaged)?;
            files.insert(rec.path, text);
        }
        Ok(files)
    }

    // One snapshots.jsonl line -> a Snapshot. `expected_id` catches lines
    // that are missing or out of order.
    fn read_snapshot(&self, line: &[u8], expected_id: usize) -> Result<Snapshot, String> {
        let rec: SnapshotRecord = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        if rec.id != expected_id {
            return Err(format!("expected id {expected_id}, found {}", rec.id));
        }
        let time = DateTime::parse_from_rfc3339(&rec.time)
            .map_err(|e| e.to_string())?
            .with_timezone(&Local);
        let contents = match &rec.hash {
            Some(hash) => Some(self.get_object(hash).map_err(|e| e.to_string())?),
            None => None,
        };
        Ok(Snapshot {
            id: rec.id,
            path: rec.path,
            kind: rec.kind,
            contents,
            time,
            offline: rec.offline,
            restored_from: rec.restored_from,
        })
    }

    // ---- making room ----

    // If .difftrail/ is bigger than `max_bytes`, delete the oldest sessions
    // (never `keep`), then every object no remaining session refers to.
    pub fn prune(&self, max_bytes: u64, keep: &str) -> PruneReport {
        let mut report = PruneReport::default();
        if self.size() <= max_bytes {
            return report;
        }
        for name in self.session_names() {
            if name == keep {
                continue;
            }
            if fs::remove_dir_all(self.session_dir(&name)).is_ok() {
                report.sessions += 1;
            }
            report.objects += self.collect_garbage();
            if self.size() <= max_bytes {
                break;
            }
        }
        report
    }

    // Every object hash named by any session's files.
    fn referenced_hashes(&self) -> HashSet<String> {
        let mut wanted = HashSet::new();
        for name in self.session_names() {
            for file in ["start.jsonl", "baseline.jsonl", "snapshots.jsonl"] {
                let Ok(bytes) = fs::read(self.session_dir(&name).join(file)) else {
                    continue;
                };
                for line in bytes.split(|b| *b == b'\n') {
                    if let Ok(HashOnly { hash: Some(h) }) = serde_json::from_slice(line) {
                        wanted.insert(h);
                    }
                }
            }
        }
        wanted
    }

    // Delete objects that no session refers to. Returns how many.
    fn collect_garbage(&self) -> usize {
        let wanted = self.referenced_hashes();
        let mut removed = 0;
        let Ok(prefixes) = fs::read_dir(self.dir.join("objects")) else {
            return 0;
        };
        for prefix in prefixes.filter_map(|e| e.ok()) {
            let folder = prefix.path();
            let prefix_name = prefix.file_name().to_string_lossy().to_string();
            let Ok(files) = fs::read_dir(&folder) else {
                continue;
            };
            for file in files.filter_map(|e| e.ok()) {
                let hash = format!("{prefix_name}{}", file.file_name().to_string_lossy());
                if !wanted.contains(&hash) && fs::remove_file(file.path()).is_ok() {
                    removed += 1;
                }
            }
            let _ = fs::remove_dir(&folder); // only succeeds when empty
        }
        removed
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub sessions: usize,
    pub objects: usize,
}

// Why a session could not be loaded. `Display` gives the text for the user.
#[derive(Debug)]
pub enum LoadError {
    Newer(u64),
    Incomplete,
    Damaged(String),
}

impl LoadError {
    // Used as `.map_err(LoadError::damaged)`: any error that can be printed
    // becomes `Damaged(text)`.
    fn damaged(e: impl std::fmt::Display) -> LoadError {
        LoadError::Damaged(e.to_string())
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Newer(v) => write!(
                f,
                "saved by a newer difftrail (format {v}, this one reads up to {FORMAT_VERSION})"
            ),
            LoadError::Incomplete => write!(f, "never finished starting"),
            LoadError::Damaged(text) => write!(f, "damaged ({text})"),
        }
    }
}

// A session read back from disk.
pub struct Loaded {
    pub name: String,
    pub meta: Meta,
    pub source: BaselineSource,
    pub start: HashMap<PathBuf, String>,
    pub baseline: HashMap<PathBuf, String>,
    pub snapshots: Vec<Snapshot>,
    pub marks: Vec<MarkEvent>,
    pub notes: Vec<String>, // problems found while loading, for the status bar
}

// ---- choosing a session at startup ----

pub struct Options {
    pub no_save: bool,
    pub new_session: bool,
    pub max_bytes: u64,
    pub baseline_mode: BaselineMode,
    // `None`: not given on the command line (a resumed session keeps its own).
    pub turn_gap: Option<Duration>,
}

// What `open` decided.
pub struct Opened {
    pub saver: Option<Saver>,
    // The old session's history, when resuming.
    pub history: Option<History>,
    // The old session's review marks (empty for a new session).
    pub reviews: Reviews,
    pub turn_gap: Duration,
    // Things to tell the user once, in the status bar.
    pub notes: Vec<String>,
}

impl Loaded {
    // Hand over the saved files and snapshots as a History.
    fn into_history(self) -> History {
        History::from_saved(self.start, self.baseline, self.source, self.snapshots)
    }
}

// Does a saved session fit what `--baseline` asks for? `auto` accepts any.
fn compatible(mode: BaselineMode, source: &BaselineSource) -> bool {
    matches!(
        (mode, source),
        (BaselineMode::Auto, _)
            | (BaselineMode::Git, BaselineSource::Git { .. })
            | (BaselineMode::Start, BaselineSource::Start)
    )
}

// The commit HEAD points to now is not the one the session compared against.
fn head_moved(source: &BaselineSource, baseline: &Baseline) -> Option<String> {
    let (BaselineSource::Git { head: old }, Baseline::Git(repo)) = (source, baseline) else {
        return None;
    };
    (*old != repo.head).then(|| format!("HEAD moved since this session: {old} → {}", repo.head))
}

// Set up saving: resume the newest session (unless `--new`), or start a
// fresh one. `--no-save` skips all of it and touches nothing on disk.
// Problems never stop difftrail from running: they become notes.
pub fn open(root: &Path, git: &Git, opts: &Options, baseline: &Baseline) -> Opened {
    let default_gap = opts.turn_gap.unwrap_or(crate::turns::DEFAULT_GAP);
    let mut notes = Vec::new();
    if opts.no_save {
        return Opened {
            saver: None,
            history: None,
            reviews: Reviews::default(),
            turn_gap: default_gap,
            notes,
        };
    }

    migrate_old_name(root, &mut notes);

    // Keep .difftrail/ out of the user's git status (see Git::exclude_locally).
    match git.exclude_locally(root, DIR_NAME) {
        Ok(true) => notes.push("added .difftrail/ to .git/info/exclude".to_string()),
        Ok(false) => {}
        Err(e) => notes.push(format!(
            "could not add .difftrail/ to .git/info/exclude: {e}"
        )),
    }

    let store = Store::new(root);
    let mut resumed: Option<Loaded> = None;
    if !opts.new_session {
        let (loaded, skipped) = store.load_latest();
        notes.extend(skipped);
        match loaded {
            Some(l) if compatible(opts.baseline_mode, &l.source) => {
                notes.extend(l.notes.iter().cloned());
                notes.extend(head_moved(&l.source, baseline));
                resumed = Some(l);
            }
            Some(_) => {
                notes.push("the last session used another baseline: new session".to_string());
            }
            None => {}
        }
    }

    // A resumed session keeps its turn gap unless one was given now.
    let turn_gap = match (&resumed, opts.turn_gap) {
        (_, Some(gap)) => gap,
        (Some(l), None) => l.meta.turn_gap(),
        (None, None) => default_gap,
    };
    let result = match &resumed {
        Some(l) => Saver::resume(&store, l, opts.max_bytes),
        None => Saver::fresh(&store, Meta::new(root, turn_gap), opts.max_bytes),
    };
    let saver = match result {
        Ok((saver, report)) => {
            if report.sessions > 0 {
                notes.push(format!(
                    "history was over the limit: removed {}",
                    crate::plural::count(report.sessions, "old session")
                ));
            }
            Some(saver)
        }
        Err(e) => {
            notes.push(format!("cannot save history: {e}"));
            None
        }
    };
    let reviews = resumed
        .as_ref()
        .map(|l| Reviews::from_events(&l.marks))
        .unwrap_or_default();
    Opened {
        saver,
        history: resumed.map(Loaded::into_history),
        reviews,
        turn_gap,
        notes,
    }
}

// ---- writing: the persistence thread ----

// What the main thread tells the writer thread.
enum SaveMsg {
    Start(PathBuf, String),
    Baseline(PathBuf, String),
    BaselineDone(BaselineSource),
    Snapshot(Box<Snapshot>),
    Mark(MarkEvent),
}

// Numbers for the help popup: how big .difftrail/ is.
#[derive(Debug, Clone)]
pub struct SavedInfo {
    pub cap_bytes: u64,
    size_at_start: u64,
    written: Arc<AtomicU64>, // bytes the writer thread has added since
}

impl SavedInfo {
    pub fn size(&self) -> u64 {
        self.size_at_start + self.written.load(Ordering::Relaxed)
    }
}

// The main thread's handle on the writer thread.
pub struct Saver {
    // `Option` so `finish` can drop the sender (which ends the writer's loop).
    tx: Option<Sender<SaveMsg>>,
    errors: Receiver<String>,
    handle: Option<JoinHandle<()>>,
    info: SavedInfo,
}

// How long `finish` waits for the writer to empty its queue.
const FINISH_TIMEOUT: Duration = Duration::from_secs(3);

impl Saver {
    // A new session folder (meta.json written, baseline not yet known).
    pub fn fresh(store: &Store, meta: Meta, max_bytes: u64) -> io::Result<(Saver, PruneReport)> {
        let mut name = Local::now().format("%Y%m%d-%H%M%S").to_string();
        // Two sessions in the same second: add a suffix. "-2" sorts after
        // the plain name, so "newest = last" still holds.
        let mut n = 1;
        while store.session_dir(&name).exists() {
            n += 1;
            name = format!("{}-{n}", &name[..15]);
        }
        let dir = store.session_dir(&name);
        fs::create_dir_all(&dir)?;
        write_meta(&dir, &meta)?;
        let start_out = BufWriter::new(File::create(dir.join("start.jsonl"))?);
        let snaps_out = BufWriter::new(File::create(dir.join("snapshots.jsonl"))?);
        Saver::spawn(store, name, meta, Some(start_out), snaps_out, max_bytes)
    }

    // Carry on an existing session: new snapshots are appended to its file.
    pub fn resume(
        store: &Store,
        loaded: &Loaded,
        max_bytes: u64,
    ) -> io::Result<(Saver, PruneReport)> {
        let path = store.session_dir(&loaded.name).join("snapshots.jsonl");
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Saver::spawn(
            store,
            loaded.name.clone(),
            loaded.meta.clone(),
            None,
            BufWriter::new(file),
            max_bytes,
        )
    }

    fn spawn(
        store: &Store,
        name: String,
        meta: Meta,
        start_out: Option<BufWriter<File>>,
        snaps_out: BufWriter<File>,
        max_bytes: u64,
    ) -> io::Result<(Saver, PruneReport)> {
        // Make room BEFORE the writer starts, so nothing is being written
        // while objects are being deleted. The current session is never removed.
        let report = store.prune(max_bytes, &name);
        let written = Arc::new(AtomicU64::new(0));
        let info = SavedInfo {
            cap_bytes: max_bytes,
            size_at_start: store.size(),
            written: Arc::clone(&written),
        };
        let (tx, rx) = mpsc::channel();
        let (err_tx, errors) = mpsc::channel();
        let mut writer = Writer {
            store: store.clone(),
            dir: store.session_dir(&name),
            meta,
            start_out,
            start_hashes: HashMap::new(),
            base_hashes: HashMap::new(),
            snaps_out,
            marks_out: None,
            written,
            errors: err_tx,
            reported: false,
        };
        let handle = thread::Builder::new()
            .name("difftrail-saver".to_string())
            .spawn(move || {
                // The loop ends when every Sender is dropped and the queue is empty.
                for msg in rx {
                    if let Err(e) = writer.handle(msg) {
                        writer.report(&e);
                    }
                }
                if let Err(e) = writer.flush_all() {
                    writer.report(&e);
                }
            })?;
        Ok((
            Saver {
                tx: Some(tx),
                errors,
                handle: Some(handle),
                info,
            },
            report,
        ))
    }

    pub fn info(&self) -> SavedInfo {
        self.info.clone()
    }

    fn send(&self, msg: SaveMsg) {
        if let Some(tx) = &self.tx {
            // If the writer thread is gone the send fails; nothing sensible
            // to do about it here (its error was reported already).
            let _ = tx.send(msg);
        }
    }

    // Call with each message from the watcher, BEFORE the app handles it:
    // this is where the start and baseline files are saved.
    pub fn observe(&self, msg: &WatchMsg) {
        match msg {
            WatchMsg::StartFile(path, text) => {
                self.send(SaveMsg::Start(path.clone(), text.clone()));
            }
            WatchMsg::BaselineFile(path, text) => {
                self.send(SaveMsg::Baseline(path.clone(), text.clone()));
            }
            WatchMsg::BaselineDone { source, .. } => {
                self.send(SaveMsg::BaselineDone(source.clone()));
            }
            _ => {}
        }
    }

    // Call with the snapshots the app recorded because of that message.
    pub fn save_new(&self, snapshots: &[Snapshot]) {
        for snap in snapshots {
            self.send(SaveMsg::Snapshot(Box::new(snap.clone())));
        }
    }

    // Call with the review marks the user just added or took away.
    pub fn save_marks(&self, events: Vec<MarkEvent>) {
        for event in events {
            self.send(SaveMsg::Mark(event));
        }
    }

    // The first problem the writer hit (disk full, ...), once.
    pub fn take_error(&self) -> Option<String> {
        self.errors.try_recv().ok()
    }

    // Close the queue and wait (a little) for the writer to finish it.
    pub fn finish(mut self) {
        self.tx = None; // dropping the Sender ends the writer's loop
        if let Some(handle) = self.handle.take() {
            let deadline = Instant::now() + FINISH_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

fn write_meta(dir: &Path, meta: &Meta) -> io::Result<()> {
    // `to_string_pretty` adds line breaks and indentation: easier to read.
    let text = serde_json::to_string_pretty(meta).map_err(io::Error::other)?;
    write_atomic(&dir.join("meta.json"), text.as_bytes())
}

// Lives on the writer thread.
struct Writer {
    store: Store,
    dir: PathBuf, // the session folder
    meta: Meta,
    // Only a new session writes start.jsonl.
    start_out: Option<BufWriter<File>>,
    start_hashes: HashMap<PathBuf, String>,
    base_hashes: HashMap<PathBuf, String>,
    // A BufWriter collects small writes in memory and sends them to the file
    // in bigger pieces, which is much faster than one disk write per line.
    // The price: until `flush()` the bytes may still be in memory, and a crash
    // would lose them. So after each snapshot line we flush.
    snaps_out: BufWriter<File>,
    // marks.jsonl, opened the first time a mark is saved.
    marks_out: Option<BufWriter<File>>,
    written: Arc<AtomicU64>,
    errors: Sender<String>,
    reported: bool,
}

impl Writer {
    fn handle(&mut self, msg: SaveMsg) -> io::Result<()> {
        match msg {
            SaveMsg::Start(path, text) => {
                let hash = self.put(&text)?;
                if let Some(out) = &mut self.start_out {
                    write_line(
                        out,
                        &FileRecord {
                            path: path.clone(),
                            hash: hash.clone(),
                        },
                    )?;
                    self.written
                        .fetch_add(80 + path.as_os_str().len() as u64, Ordering::Relaxed);
                    self.start_hashes.insert(path, hash);
                }
            }
            SaveMsg::Baseline(path, text) => {
                let hash = self.put(&text)?;
                self.base_hashes.insert(path, hash);
            }
            SaveMsg::BaselineDone(source) => self.finish_baseline(source)?,
            SaveMsg::Snapshot(snap) => {
                // The text first, then the line that names it: a line never
                // points at an object that doesn't exist.
                let hash = match &snap.contents {
                    Some(text) => Some(self.put(text)?),
                    None => None,
                };
                let rec = SnapshotRecord {
                    id: snap.id,
                    time: snap.time.to_rfc3339(),
                    path: snap.path.clone(),
                    kind: snap.kind,
                    hash,
                    offline: snap.offline,
                    restored_from: snap.restored_from,
                };
                let bytes = write_line(&mut self.snaps_out, &rec)?;
                self.snaps_out.flush()?; // now it is really in the file
                self.written.fetch_add(bytes, Ordering::Relaxed);
            }
            SaveMsg::Mark(event) => {
                // `if let ... else` opens the file only the first time. After
                // that `marks_out` holds it and we reuse it.
                let out = match &mut self.marks_out {
                    Some(out) => out,
                    None => {
                        let file = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(self.dir.join("marks.jsonl"))?;
                        self.marks_out.insert(BufWriter::new(file))
                    }
                };
                let bytes = write_line(out, &event)?;
                out.flush()?;
                self.written.fetch_add(bytes, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    // Save an object and count the bytes it took.
    fn put(&mut self, text: &str) -> io::Result<String> {
        let (hash, bytes) = self.store.put_object(text)?;
        self.written.fetch_add(bytes, Ordering::Relaxed);
        Ok(hash)
    }

    // The baseline is complete: finish start.jsonl, write baseline.jsonl only
    // if it differs, and mark the session ready by filling in meta.json.
    fn finish_baseline(&mut self, source: BaselineSource) -> io::Result<()> {
        if let Some(out) = &mut self.start_out {
            out.flush()?;
        }
        if let BaselineSource::Git { head } = &source {
            if self.base_hashes != self.start_hashes {
                // Sorted, so the file is the same every time it is written.
                let mut rows: Vec<(&PathBuf, &String)> = self.base_hashes.iter().collect();
                rows.sort();
                let mut out = BufWriter::new(File::create(self.dir.join("baseline.jsonl"))?);
                for (path, hash) in rows {
                    write_line(
                        &mut out,
                        &FileRecord {
                            path: path.clone(),
                            hash: hash.clone(),
                        },
                    )?;
                }
                out.flush()?;
            }
            self.meta.baseline = Some("git".to_string());
            self.meta.head = Some(head.clone());
        } else {
            self.meta.baseline = Some("start".to_string());
            self.meta.head = None;
        }
        write_meta(&self.dir, &self.meta)
    }

    fn flush_all(&mut self) -> io::Result<()> {
        if let Some(out) = &mut self.start_out {
            out.flush()?;
        }
        self.snaps_out.flush()
    }

    // Tell the main thread, but only about the first problem.
    fn report(&mut self, e: &io::Error) {
        debuglog::write(format!("saving history failed: {e}"));
        if !self.reported {
            self.reported = true;
            let _ = self.errors.send(format!("saving history failed: {e}"));
        }
    }
}

// One JSON value, then a newline. Returns the bytes written.
fn write_line(out: &mut impl Write, value: &impl Serialize) -> io::Result<u64> {
    let text = serde_json::to_string(value).map_err(io::Error::other)?;
    out.write_all(text.as_bytes())?;
    out.write_all(b"\n")?;
    Ok(text.len() as u64 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::temp;
    use crate::snapshot::History;

    const BIG: u64 = u64::MAX;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn feed(saver: &Saver, history: &mut History, path: &str, text: Option<&str>, offline: bool) {
        let before = history.snapshots.len();
        let text = text.map(str::to_string);
        if offline {
            history.record_offline(&p(path), text);
        } else {
            history.record(&p(path), text);
        }
        saver.save_new(&history.snapshots[before..]);
    }

    // Save a small session: a start file, a modification, a creation, a
    // deletion and an offline change. Returns the History as it was saved.
    fn save_sample(root: &Path, source: BaselineSource) -> History {
        let store = Store::new(root);
        let mut meta = Meta::new(root, Duration::from_secs(3));
        meta.root = root.to_path_buf();
        let (saver, _) = Saver::fresh(&store, meta, BIG).unwrap();
        let mut history = History::new();
        for (path, text) in [("a.txt", "one\n"), ("sub dir/b.txt", "bee\n")] {
            saver.observe(&WatchMsg::StartFile(p(path), text.into()));
            history.set_start(p(path), text.into());
        }
        if let BaselineSource::Git { .. } = source {
            for (path, text) in [("a.txt", "committed\n"), ("sub dir/b.txt", "bee\n")] {
                saver.observe(&WatchMsg::BaselineFile(p(path), text.into()));
                history.set_git_baseline(p(path), text.into());
            }
        }
        saver.observe(&WatchMsg::BaselineDone {
            files: 2,
            source: source.clone(),
            note: None,
        });
        history.finish_baseline(source);
        feed(&saver, &mut history, "a.txt", Some("two\n"), false);
        feed(&saver, &mut history, "new.txt", Some("héllo ✓\n"), false);
        feed(&saver, &mut history, "sub dir/b.txt", None, false);
        feed(&saver, &mut history, "a.txt", Some("three\n"), true);
        saver.finish();
        history
    }

    fn load(root: &Path) -> (History, Loaded) {
        let (loaded, notes) = Store::new(root).load_latest();
        assert!(notes.is_empty(), "{notes:?}");
        let mut loaded = loaded.expect("a session to load");
        let history = History::from_saved(
            std::mem::take(&mut loaded.start),
            std::mem::take(&mut loaded.baseline),
            loaded.source.clone(),
            std::mem::take(&mut loaded.snapshots),
        );
        (history, loaded)
    }

    fn assert_same(a: &History, b: &History) {
        assert_eq!(a.snapshots.len(), b.snapshots.len());
        for (x, y) in a.snapshots.iter().zip(&b.snapshots) {
            assert_eq!(x.id, y.id);
            assert_eq!(x.path, y.path);
            assert_eq!(x.kind, y.kind);
            assert_eq!(x.contents, y.contents);
            assert_eq!(x.offline, y.offline);
            assert_eq!(x.restored_from, y.restored_from);
            // RFC 3339 keeps nanoseconds, so the time survives exactly.
            assert_eq!(x.time, y.time);
        }
        assert_eq!(a.baseline_label(), b.baseline_label());
        assert_eq!(a.launch_changes(), b.launch_changes());
        for path in ["a.txt", "sub dir/b.txt", "new.txt", "nope.txt"] {
            let path = p(path);
            assert_eq!(a.start_of(&path), b.start_of(&path), "{path:?}");
            assert_eq!(a.baseline_of(&path), b.baseline_of(&path), "{path:?}");
            for id in 0..=a.snapshots.len() {
                assert_eq!(a.contents_at(&path, id), b.contents_at(&path, id));
            }
        }
        let mut la: Vec<_> = a.latest_files().collect();
        let mut lb: Vec<_> = b.latest_files().collect();
        la.sort();
        lb.sort();
        assert_eq!(la, lb);
    }

    #[test]
    fn round_trip_with_start_baseline() {
        let root = temp("store-roundtrip-start");
        let saved = save_sample(&root, BaselineSource::Start);
        let (loaded, _) = load(&root);
        assert_same(&saved, &loaded);
        assert_eq!(loaded.baseline_label(), "start");
        // The offline flag came back too.
        assert!(!loaded.snapshots[0].offline && loaded.snapshots[3].offline);
        // No baseline.jsonl: it would have been a copy of start.jsonl.
        let session = Store::new(&root).session_names().pop().unwrap();
        let dir = root.join(".difftrail/sessions").join(session);
        assert!(dir.join("start.jsonl").exists());
        assert!(!dir.join("baseline.jsonl").exists());
    }

    #[test]
    fn round_trip_with_git_baseline() {
        let root = temp("store-roundtrip-git");
        let saved = save_sample(
            &root,
            BaselineSource::Git {
                head: "a1b2c3d".into(),
            },
        );
        let (loaded, session) = load(&root);
        assert_same(&saved, &loaded);
        assert_eq!(loaded.baseline_label(), "HEAD a1b2c3d");
        assert_eq!(loaded.launch_changes(), [p("a.txt")]);
        assert_eq!(session.meta.head.as_deref(), Some("a1b2c3d"));
        // The baseline differs from start here, so it has its own file.
        let dir = root.join(".difftrail/sessions").join(&session.name);
        assert!(dir.join("baseline.jsonl").exists());
    }

    #[test]
    fn restored_from_round_trips_and_an_older_line_without_it_still_loads() {
        let root = temp("store-restored-from");
        let store = Store::new(&root);
        let mut meta = Meta::new(&root, Duration::from_secs(3));
        meta.root = root.to_path_buf();
        let (saver, _) = Saver::fresh(&store, meta, BIG).unwrap();
        let mut history = History::new();
        saver.observe(&WatchMsg::StartFile(p("a.txt"), "one\n".into()));
        history.set_start(p("a.txt"), "one\n".into());
        saver.observe(&WatchMsg::BaselineDone {
            files: 1,
            source: BaselineSource::Start,
            note: None,
        });
        history.finish_baseline(BaselineSource::Start);
        // An ordinary change (no restored_from)...
        feed(&saver, &mut history, "a.txt", Some("two\n"), false);
        // ...then a restore (has one).
        let before = history.snapshots.len();
        history.record_restore(&p("a.txt"), Some("one\n".into()), 1);
        saver.save_new(&history.snapshots[before..]);
        saver.finish();

        let name = Store::new(&root).session_names().pop().unwrap();
        let file = root
            .join(".difftrail/sessions")
            .join(&name)
            .join("snapshots.jsonl");
        let text = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines[0].contains("restored_from"), "{}", lines[0]);
        assert!(lines[1].contains("\"restored_from\":1"), "{}", lines[1]);

        let (loaded, notes) = Store::new(&root).load_latest();
        assert!(notes.is_empty(), "{notes:?}");
        let loaded = loaded.unwrap();
        assert_eq!(loaded.snapshots[0].restored_from, None);
        assert_eq!(loaded.snapshots[1].restored_from, Some(1));

        // A line saved by an older difftrail, with no restored_from key at all,
        // still loads as None (not an error).
        let raw = r#"{"id":1,"time":"2026-01-01T00:00:00+00:00","path":"old.txt","kind":"created","hash":null}"#;
        let rec: SnapshotRecord = serde_json::from_str(raw).unwrap();
        assert_eq!(rec.restored_from, None);
    }

    #[test]
    fn the_files_are_readable_json() {
        let root = temp("store-readable");
        save_sample(&root, BaselineSource::Start);
        let name = Store::new(&root).session_names().pop().unwrap();
        let dir = root.join(".difftrail/sessions").join(name);
        let meta = fs::read_to_string(dir.join("meta.json")).unwrap();
        assert!(meta.contains("\"format_version\": 1"), "{meta}");
        assert!(meta.contains("\"baseline\": \"start\""), "{meta}");
        let snaps = fs::read_to_string(dir.join("snapshots.jsonl")).unwrap();
        let lines: Vec<&str> = snaps.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("\"kind\":\"modified\""), "{}", lines[0]);
        assert!(lines[2].contains("\"hash\":null"), "{}", lines[2]);
        assert!(lines[3].contains("\"offline\":true"), "{}", lines[3]);
    }

    #[test]
    fn identical_contents_are_stored_once_even_across_sessions() {
        let root = temp("store-dedup");
        let store = Store::new(&root);
        let (h1, written1) = store.put_object("same text\n").unwrap();
        let (h2, written2) = store.put_object("same text\n").unwrap();
        assert_eq!(h1, h2);
        assert!(written1 > 0);
        assert_eq!(written2, 0, "the second save must write nothing");
        assert_eq!(count_objects(&root), 1);
        assert_eq!(store.get_object(&h1).unwrap(), "same text\n");

        // Two whole sessions with the same files share their objects.
        save_sample(&root, BaselineSource::Start);
        let after_one = count_objects(&root);
        save_sample(&root, BaselineSource::Start);
        assert_eq!(count_objects(&root), after_one);
        assert_eq!(store.session_names().len(), 2);
    }

    fn count_objects(root: &Path) -> usize {
        let mut n = 0;
        for prefix in fs::read_dir(root.join(".difftrail/objects")).unwrap() {
            n += fs::read_dir(prefix.unwrap().path()).unwrap().count();
        }
        n
    }

    #[test]
    fn a_truncated_last_line_is_skipped_with_a_note_and_repaired() {
        let root = temp("store-truncated");
        let saved = save_sample(&root, BaselineSource::Start);
        let store = Store::new(&root);
        let name = store.session_names().pop().unwrap();
        let file = root
            .join(".difftrail/sessions")
            .join(&name)
            .join("snapshots.jsonl");
        // A crash in the middle of writing the 5th line.
        let mut f = OpenOptions::new().append(true).open(&file).unwrap();
        f.write_all(b"{\"id\":5,\"time\":\"2026-01-0").unwrap();
        drop(f);

        let (loaded, _) = store.load_latest();
        let loaded = loaded.unwrap();
        assert_eq!(loaded.snapshots.len(), saved.snapshots.len());
        assert_eq!(loaded.notes.len(), 1);
        assert!(loaded.notes[0].contains("1 line"), "{:?}", loaded.notes);

        // The file was repaired, so appending again produces valid lines.
        let (saver, _) = Saver::resume(&store, &loaded, BIG).unwrap();
        let mut history = History::from_saved(
            loaded.start.clone(),
            loaded.baseline.clone(),
            loaded.source.clone(),
            loaded.snapshots.clone(),
        );
        feed(&saver, &mut history, "late.txt", Some("late\n"), false);
        saver.finish();
        let (again, notes) = store.load_latest();
        assert!(notes.is_empty());
        let again = again.unwrap();
        assert!(again.notes.is_empty(), "{:?}", again.notes);
        assert_eq!(again.snapshots.len(), saved.snapshots.len() + 1);
        assert_eq!(again.snapshots.last().unwrap().path, p("late.txt"));
    }

    #[test]
    fn a_last_line_missing_only_its_newline_is_kept() {
        let root = temp("store-no-newline");
        let saved = save_sample(&root, BaselineSource::Start);
        let store = Store::new(&root);
        let name = store.session_names().pop().unwrap();
        let file = root
            .join(".difftrail/sessions")
            .join(name)
            .join("snapshots.jsonl");
        let mut text = fs::read_to_string(&file).unwrap();
        text.pop(); // remove the final newline
        fs::write(&file, text).unwrap();
        let loaded = store.load_latest().0.unwrap();
        assert_eq!(loaded.snapshots.len(), saved.snapshots.len());
        assert!(loaded.notes.is_empty());
        assert!(fs::read_to_string(&file).unwrap().ends_with('\n'));
    }

    #[test]
    fn a_session_from_a_newer_format_is_skipped_not_misread() {
        let root = temp("store-newer");
        save_sample(&root, BaselineSource::Start);
        let store = Store::new(&root);
        let name = store.session_names().pop().unwrap();
        let meta = root
            .join(".difftrail/sessions")
            .join(&name)
            .join("meta.json");
        // A "future" file: higher version and a shape we don't know.
        fs::write(&meta, r#"{"format_version": 99, "something_new": [1,2]}"#).unwrap();
        let (loaded, notes) = store.load_latest();
        assert!(loaded.is_none());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("newer difftrail"), "{notes:?}");
        assert!(notes[0].contains("99"), "{notes:?}");
        assert!(meta.exists(), "the session must be left alone");
    }

    #[test]
    fn an_older_complete_session_is_used_when_the_newest_never_finished_starting() {
        let root = temp("store-incomplete");
        save_sample(&root, BaselineSource::Start);
        let store = Store::new(&root);
        // A newer session whose baseline never completed (crash at startup).
        let (saver, _) =
            Saver::fresh(&store, Meta::new(&root, Duration::from_secs(3)), BIG).unwrap();
        saver.finish();
        assert_eq!(store.session_names().len(), 2);
        let (loaded, notes) = store.load_latest();
        assert!(notes.is_empty());
        assert_eq!(loaded.unwrap().snapshots.len(), 4);
    }

    #[test]
    fn object_hashes_from_files_cannot_escape_the_objects_folder() {
        let root = temp("store-evil");
        let store = Store::new(&root);
        assert!(store.get_object("../../etc/passwd").is_err());
        assert!(store.get_object(&"A".repeat(64)).is_err()); // not lowercase hex
        assert!(store.get_object(&"a".repeat(64)).is_err()); // valid, but absent
    }

    #[test]
    fn a_damaged_object_is_detected() {
        let root = temp("store-bitrot");
        let store = Store::new(&root);
        let (hash, _) = store.put_object("precious\n").unwrap();
        let other = zstd::encode_all(&b"something else"[..], 3).unwrap();
        fs::write(store.object_path(&hash), other).unwrap();
        let err = store.get_object(&hash).unwrap_err();
        assert!(err.to_string().contains("damaged"), "{err}");
    }

    #[test]
    fn pruning_deletes_the_oldest_sessions_and_unused_objects_but_never_the_current() {
        let root = temp("store-prune");
        let store = Store::new(&root);
        // Three sessions, each with its own distinct, incompressible-ish text.
        let mut names = Vec::new();
        for i in 0..3 {
            let (saver, _) =
                Saver::fresh(&store, Meta::new(&root, Duration::from_secs(3)), BIG).unwrap();
            let text: String = (0..4000)
                .map(|n| format!("{i}-{}\n", n * 7919 % 10007))
                .collect();
            saver.observe(&WatchMsg::StartFile(p("f.txt"), text));
            saver.observe(&WatchMsg::BaselineDone {
                files: 1,
                source: BaselineSource::Start,
                note: None,
            });
            saver.finish();
            names.push(store.session_names().pop().unwrap());
        }
        assert_eq!(store.session_names(), names);
        let objects_before = count_objects(&root);
        assert_eq!(objects_before, 3);

        // A cap of 0 wants everything gone, but the current session stays.
        let current = names[2].clone();
        let report = store.prune(0, &current);
        assert_eq!(report.sessions, 2);
        assert_eq!(report.objects, 2);
        assert_eq!(store.session_names(), std::slice::from_ref(&current));
        assert_eq!(count_objects(&root), 1);
        // And what is left still loads.
        assert!(store.load_session(&current).is_ok());
    }

    #[test]
    fn pruning_does_nothing_when_under_the_cap_and_stops_once_there_is_room() {
        let root = temp("store-prune-stop");
        let store = Store::new(&root);
        for i in 0..3 {
            let (saver, _) =
                Saver::fresh(&store, Meta::new(&root, Duration::from_secs(3)), BIG).unwrap();
            let text: String = (0..4000)
                .map(|n| format!("{i}:{}\n", n * 7919 % 10007))
                .collect();
            saver.observe(&WatchMsg::StartFile(p("f.txt"), text));
            saver.observe(&WatchMsg::BaselineDone {
                files: 1,
                source: BaselineSource::Start,
                note: None,
            });
            saver.finish();
        }
        let names = store.session_names();
        assert_eq!(store.prune(BIG, &names[2]), PruneReport::default());
        assert_eq!(store.session_names().len(), 3);
        // Room for two sessions' worth: only the oldest has to go.
        let one = store.size() / 3;
        let report = store.prune(one * 2 + one / 2, &names[2]);
        assert_eq!(report.sessions, 1);
        assert_eq!(store.session_names(), names[1..].to_vec());
    }

    #[test]
    fn size_and_written_bytes_are_tracked_for_the_help_popup() {
        let root = temp("store-size");
        let store = Store::new(&root);
        let (saver, _) =
            Saver::fresh(&store, Meta::new(&root, Duration::from_secs(3)), BIG).unwrap();
        let info = saver.info();
        let before = info.size();
        saver.observe(&WatchMsg::StartFile(p("a.txt"), "x".repeat(5000)));
        saver.observe(&WatchMsg::BaselineDone {
            files: 1,
            source: BaselineSource::Start,
            note: None,
        });
        saver.finish();
        assert!(info.size() > before);
        // It is an estimate, but should be in the right range of the real size.
        let real = store.size();
        assert!(
            info.size() <= real + 200 && real <= info.size() + 400,
            "{} vs {real}",
            info.size()
        );
    }

    #[test]
    fn session_names_in_the_same_second_stay_in_order() {
        let root = temp("store-names");
        let store = Store::new(&root);
        for _ in 0..3 {
            let (saver, _) =
                Saver::fresh(&store, Meta::new(&root, Duration::from_secs(3)), BIG).unwrap();
            saver.finish();
        }
        let names = store.session_names();
        assert_eq!(names.len(), 3);
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), 3);
    }

    // ---- open(): choosing between resume and fresh ----

    fn opts(mode: BaselineMode) -> Options {
        Options {
            no_save: false,
            new_session: false,
            max_bytes: BIG,
            baseline_mode: mode,
            turn_gap: None,
        }
    }

    fn start_baseline() -> Baseline {
        Baseline::Start { note: None }
    }

    fn open_and_close(root: &Path, o: &Options, b: &Baseline) -> Opened {
        let mut opened = open(root, &Git::system(), o, b);
        if let Some(saver) = opened.saver.take() {
            saver.finish();
        }
        opened
    }

    #[test]
    fn no_save_touches_nothing_on_disk() {
        let root = temp("open-nosave");
        let mut o = opts(BaselineMode::Auto);
        o.no_save = true;
        let opened = open(&root, &Git::system(), &o, &start_baseline());
        assert!(opened.saver.is_none() && opened.history.is_none());
        assert!(opened.notes.is_empty());
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            0,
            "not even .difftrail/"
        );

        // Not even when an old session is sitting there.
        save_sample(&root, BaselineSource::Start);
        let before = Store::new(&root).size();
        let opened = open(&root, &Git::system(), &o, &start_baseline());
        assert!(opened.history.is_none());
        assert_eq!(Store::new(&root).size(), before);
    }

    #[test]
    fn a_second_open_resumes_the_first_and_new_does_not() {
        let root = temp("open-resume");
        let first = open_and_close(&root, &opts(BaselineMode::Auto), &start_baseline());
        assert!(first.history.is_none(), "nothing to resume yet");

        save_sample(&root, BaselineSource::Start);
        let resumed = open_and_close(&root, &opts(BaselineMode::Auto), &start_baseline());
        assert_eq!(resumed.history.as_ref().unwrap().snapshots.len(), 4);
        assert!(resumed.notes.is_empty(), "{:?}", resumed.notes);

        let mut o = opts(BaselineMode::Auto);
        o.new_session = true;
        let fresh = open_and_close(&root, &o, &start_baseline());
        assert!(fresh.history.is_none());
    }

    #[test]
    fn review_marks_are_saved_and_come_back_on_resume() {
        use crate::review::{Mark, MarkEvent};
        let root = temp("marks-resume");
        save_sample(&root, BaselineSource::Start);
        let a = Mark::of(&p("a.txt"), Some("three\n"));
        let gone = Mark::of(&p("sub dir/b.txt"), None);

        // Reopen the session and mark two files, then take one mark away.
        let opened = open(
            &root,
            &Git::system(),
            &opts(BaselineMode::Auto),
            &start_baseline(),
        );
        let saver = opened.saver.unwrap();
        saver.save_marks(vec![
            MarkEvent::now(a.clone(), true),
            MarkEvent::now(gone.clone(), true),
            MarkEvent::now(gone.clone(), false),
        ]);
        saver.finish();

        let again = open(
            &root,
            &Git::system(),
            &opts(BaselineMode::Auto),
            &start_baseline(),
        );
        again.saver.unwrap().finish();
        assert!(again.reviews.is_reviewed(&a));
        assert!(!again.reviews.is_reviewed(&gone));
        assert!(again.notes.is_empty(), "{:?}", again.notes);
    }

    #[test]
    fn a_damaged_marks_line_is_skipped_and_noted() {
        use crate::review::{Mark, MarkEvent};
        let root = temp("marks-damaged");
        save_sample(&root, BaselineSource::Start);
        let name = Store::new(&root).session_names().pop().unwrap();
        let file = root
            .join(".difftrail/sessions")
            .join(name)
            .join("marks.jsonl");
        let good = MarkEvent::now(Mark::of(&p("a.txt"), Some("three\n")), true);
        let text = format!("{}\n{{\"pa", serde_json::to_string(&good).unwrap());
        fs::write(&file, text).unwrap();

        let (loaded, _) = Store::new(&root).load_latest();
        let loaded = loaded.unwrap();
        assert_eq!(loaded.marks, vec![good]);
        assert!(
            loaded.notes.iter().any(|n| n.contains("marks.jsonl")),
            "{:?}",
            loaded.notes
        );
        // Rewritten without the bad line, ending in a newline.
        assert!(fs::read_to_string(&file).unwrap().ends_with("}\n"));
    }

    #[test]
    fn the_saved_turn_gap_is_kept_unless_one_is_given() {
        let root = temp("open-gap");
        let store = Store::new(&root);
        let (saver, _) =
            Saver::fresh(&store, Meta::new(&root, Duration::from_millis(7500)), BIG).unwrap();
        saver.observe(&WatchMsg::BaselineDone {
            files: 0,
            source: BaselineSource::Start,
            note: None,
        });
        saver.finish();
        let resumed = open_and_close(&root, &opts(BaselineMode::Auto), &start_baseline());
        assert_eq!(resumed.turn_gap, Duration::from_millis(7500));
        let mut o = opts(BaselineMode::Auto);
        o.turn_gap = Some(Duration::from_secs(1));
        assert_eq!(
            open_and_close(&root, &o, &start_baseline()).turn_gap,
            Duration::from_secs(1)
        );
    }

    #[test]
    fn an_explicit_baseline_that_differs_from_the_saved_one_starts_a_new_session() {
        let root = temp("open-mismatch");
        save_sample(&root, BaselineSource::Start);
        let opened = open_and_close(&root, &opts(BaselineMode::Git), &start_baseline());
        assert!(opened.history.is_none());
        assert!(
            opened.notes.iter().any(|n| n.contains("another baseline")),
            "{:?}",
            opened.notes
        );
        // Asking for the same kind resumes fine.
        let root = temp("open-match");
        save_sample(&root, BaselineSource::Start);
        let opened = open_and_close(&root, &opts(BaselineMode::Start), &start_baseline());
        assert!(opened.history.is_some());
    }

    #[test]
    fn a_moved_head_is_noted_but_the_session_still_resumes() {
        crate::git::tests::need_git!();
        let repo = crate::git::tests::repo_with_files("open-head", &[("a.txt", "one\n")]);
        let git = Git::system();
        let old = git.discover(&repo).unwrap();
        save_sample(
            &repo,
            BaselineSource::Git {
                head: old.head.clone(),
            },
        );
        // Same HEAD: no note.
        let same = open_and_close(
            &repo,
            &opts(BaselineMode::Auto),
            &Baseline::Git(old.clone()),
        );
        assert!(same.history.is_some());
        assert!(
            !same.notes.iter().any(|n| n.contains("HEAD moved")),
            "{:?}",
            same.notes
        );

        // A new commit moves HEAD.
        fs::write(repo.join("a.txt"), "two\n").unwrap();
        crate::git::tests::git(&repo, &["commit", "-q", "-am", "second"]);
        let new = git.discover(&repo).unwrap();
        assert_ne!(old.head, new.head);
        let moved = open_and_close(
            &repo,
            &opts(BaselineMode::Auto),
            &Baseline::Git(new.clone()),
        );
        let expect = format!("HEAD moved since this session: {} → {}", old.head, new.head);
        assert!(moved.notes.contains(&expect), "{:?}", moved.notes);
        let history = moved.history.expect("still resumed");
        assert_eq!(history.baseline_label(), format!("HEAD {}", old.head));
    }

    #[test]
    fn opening_a_repo_adds_the_exclude_line_only_the_first_time() {
        crate::git::tests::need_git!();
        let repo = crate::git::tests::repo_with_files("open-exclude", &[("a.txt", "one\n")]);
        let first = open_and_close(&repo, &opts(BaselineMode::Auto), &start_baseline());
        assert!(
            first.notes.iter().any(|n| n.contains("added .difftrail/")),
            "{:?}",
            first.notes
        );
        let second = open_and_close(&repo, &opts(BaselineMode::Auto), &start_baseline());
        assert!(
            !second.notes.iter().any(|n| n.contains("added .difftrail/")),
            "{:?}",
            second.notes
        );
    }

    #[test]
    fn opening_prunes_old_sessions_but_keeps_the_one_it_resumes() {
        let root = temp("open-prune");
        save_sample(&root, BaselineSource::Start);
        save_sample(&root, BaselineSource::Start);
        assert_eq!(Store::new(&root).session_names().len(), 2);
        let mut o = opts(BaselineMode::Auto);
        o.max_bytes = 0;
        let opened = open_and_close(&root, &o, &start_baseline());
        assert!(
            opened
                .notes
                .iter()
                .any(|n| n.contains("removed 1 old session")),
            "{:?}",
            opened.notes
        );
        // The newest was resumed, so it is the one that was kept.
        assert_eq!(opened.history.unwrap().snapshots.len(), 4);
        assert_eq!(Store::new(&root).session_names().len(), 1);
    }

    #[test]
    fn a_project_saved_under_the_old_name_rewind_is_brought_over() {
        let root = temp("open-old-name");
        save_sample(&root, BaselineSource::Start);
        // Make it look like Rewind saved it: old folder name, old meta key.
        fs::rename(root.join(DIR_NAME), root.join(".rewind")).unwrap();
        let sessions = root.join(".rewind/sessions");
        let name = fs::read_dir(&sessions)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        let meta = sessions.join(&name).join("meta.json");
        let text = fs::read_to_string(&meta).unwrap();
        assert!(text.contains("app_version"), "{text}");
        fs::write(&meta, text.replace("app_version", "rewind_version")).unwrap();
        fs::write(root.join(".rewindignore"), "x\n").unwrap();

        let opened = open_and_close(&root, &opts(BaselineMode::Auto), &start_baseline());
        assert!(
            opened
                .notes
                .iter()
                .any(|n| n.contains("moved .rewind/ to .difftrail/")),
            "{:?}",
            opened.notes
        );
        assert!(
            opened
                .notes
                .iter()
                .any(|n| n.contains("rename it to .difftrailignore")),
            "{:?}",
            opened.notes
        );
        assert!(!root.join(".rewind").exists());
        // The old session was resumed, not replaced by a new one.
        assert_eq!(opened.history.unwrap().snapshots.len(), 4);
        assert_eq!(Store::new(&root).session_names().len(), 1);
    }
}
