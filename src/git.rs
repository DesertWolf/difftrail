// Git, by talking to the `git` command-line program. No git library: we start
// the program with `std::process::Command`, give it arguments, and read what
// it prints. That keeps the project small and means we always agree with the
// git the user has installed.
//
// What we need from git:
//   1. Is the watched folder inside a repository that has a commit?
//   2. What did every tracked file under the folder look like at HEAD?
//      (Read in ONE `git cat-file --batch` process, not one process per file.)

use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

// Same limit as for files on disk.
const MAX_FILE_SIZE: u64 = 1024 * 1024;

// ---- errors ----
//
// A small enum of the ways git can fail. Each variant is a different thing the
// caller may want to handle differently (e.g. "no git" and "not a repo" fall
// back to the start baseline quietly, but with `--baseline git` they are
// errors). Implementing `Display` gives each a human-readable message, and
// `std::error::Error` lets it work with `?` and `Box<dyn Error>`.
#[derive(Debug)]
pub enum GitError {
    NotInstalled,
    NotARepo,
    NoCommits,
    // git ran but failed; holds its error text.
    Failed(String),
    Io(io::Error),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitError::NotInstalled => write!(f, "the `git` command was not found"),
            GitError::NotARepo => write!(f, "not inside a git repository"),
            GitError::NoCommits => write!(f, "the repository has no commits yet"),
            GitError::Failed(text) => write!(f, "git failed: {text}"),
            GitError::Io(e) => write!(f, "I/O error talking to git: {e}"),
        }
    }
}

impl std::error::Error for GitError {}

// `From` lets `?` turn an `io::Error` into a `GitError` automatically.
impl From<io::Error> for GitError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound {
            GitError::NotInstalled // the program itself wasn't found
        } else {
            GitError::Io(e)
        }
    }
}

// ---- running git ----

// Which program to run (normally `git`) and any extra environment variables.
// Making this a value instead of hard-coding "git" lets tests point at a
// program that doesn't exist, or limit how far git searches for a repository.
#[derive(Debug, Clone)]
pub struct Git {
    program: OsString,
    env: Vec<(String, String)>,
}

impl Git {
    pub fn system() -> Self {
        Git {
            program: "git".into(),
            env: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn with_program(program: &str) -> Self {
        Git {
            program: program.into(),
            env: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    // A `Command` is a builder for starting a program: add arguments, set the
    // working directory and environment, then run it. `-C dir` makes git act
    // as if it had been started in `dir`.
    fn command(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.arg("-C").arg(dir);
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
        cmd
    }

    // Run git to completion and return what it printed to stdout.
    // `.output()` waits for the program and collects stdout and stderr.
    fn run(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
        let output = self.command(dir).args(args).output()?; // NotFound -> NotInstalled
        if output.status.success() {
            Ok(output.stdout)
        } else {
            let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(GitError::Failed(text))
        }
    }

    fn run_text(&self, dir: &Path, args: &[&str]) -> Result<String, GitError> {
        let bytes = self.run(dir, args)?;
        Ok(String::from_utf8_lossy(&bytes).trim().to_string())
    }

    // Make git ignore `name` (a folder inside `dir`) WITHOUT touching the
    // project's .gitignore, which belongs to the user. The place for private
    // ignores is `.git/info/exclude`: it works like .gitignore but is never
    // committed. Returns Ok(true) if we added the line, Ok(false) if it was
    // already there or `dir` is not in a repository (nothing to do).
    pub fn exclude_locally(&self, dir: &Path, name: &str) -> Result<bool, GitError> {
        // `--show-prefix` is the path from the repository root down to `dir`
        // ("" at the top, "sub/dir/" below it), so the pattern can be exact.
        let prefix = match self.run_text(dir, &["rev-parse", "--show-prefix"]) {
            Ok(text) => text,
            Err(GitError::NotARepo | GitError::NotInstalled) => return Ok(false),
            Err(GitError::Failed(text)) if text.contains("not a git repository") => {
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        // Ask git where the file is (it may be a worktree or submodule).
        let file = self.run_text(dir, &["rev-parse", "--git-path", "info/exclude"])?;
        let file = PathBuf::from(file);
        let file = if file.is_absolute() {
            file
        } else {
            dir.join(file)
        };
        // A leading `/` anchors the pattern to the repository root; the
        // trailing `/` means "folders only".
        let line = format!("/{prefix}{name}/");
        let existing = std::fs::read_to_string(&file).unwrap_or_default();
        if existing.lines().any(|l| l.trim() == line) {
            return Ok(false);
        }
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        // Appending: keep what is there, and make sure we start on a new line.
        let mut text = existing;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&line);
        text.push('\n');
        std::fs::write(&file, text)?;
        Ok(true)
    }

    // Is `dir` inside a repository with at least one commit?
    pub fn discover(&self, dir: &Path) -> Result<Repo, GitError> {
        let toplevel = match self.run_text(dir, &["rev-parse", "--show-toplevel"]) {
            Ok(text) => PathBuf::from(text),
            // git's message for "no repository here" always says this:
            Err(GitError::Failed(text)) if text.contains("not a git repository") => {
                return Err(GitError::NotARepo);
            }
            Err(e) => return Err(e),
        };
        // `HEAD` doesn't exist until the first commit.
        let head = match self.run_text(dir, &["rev-parse", "--short", "HEAD"]) {
            Ok(text) if !text.is_empty() => text,
            Ok(_) | Err(GitError::Failed(_)) => return Err(GitError::NoCommits),
            Err(e) => return Err(e),
        };
        Ok(Repo {
            git: self.clone(),
            toplevel,
            head,
        })
    }
}

// A repository we found, and the commit we'll compare against.
#[derive(Debug, Clone)]
pub struct Repo {
    git: Git,
    pub toplevel: PathBuf, // the repository's root (may be above the watched folder)
    pub head: String,      // short hash of HEAD, e.g. "a1b2c3d"
}

// One file in the HEAD tree.
struct TreeEntry {
    oid: String,
    path: PathBuf, // relative to the watched folder
}

impl Repo {
    // Load the contents of every tracked text file under `dir` as of HEAD,
    // calling `on_file(path, text)` for each. Paths are relative to `dir`
    // (which may be a subfolder of the repository). Returns how many files
    // were loaded.
    //
    //  - `skip(path)`: return true for paths we don't want (ignored files).
    //  - `on_file` returns false to stop early (nobody is listening any more).
    //  - `stop`: the program is shutting down.
    //
    // TODO: HEAD is read once, at launch. If the user commits during the
    // session the baseline stays as it was at launch. To follow HEAD, watch
    // `.git/HEAD` (and the branch ref) and reload from here.
    pub fn load_head(
        &self,
        dir: &Path,
        mut skip: impl FnMut(&Path) -> bool,
        stop: &AtomicBool,
        mut on_file: impl FnMut(PathBuf, String) -> bool,
    ) -> Result<usize, GitError> {
        let entries = self.list_tree(dir, &mut skip)?;
        if entries.is_empty() {
            return Ok(0);
        }

        // ONE `git cat-file --batch` process for all files: we write object
        // names (one per line) to its stdin, and it answers on stdout with a
        // header line and then the contents, for each, in order.
        let mut child = self
            .git
            .command(dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| GitError::Failed("no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| GitError::Failed("no stdout".into()))?;

        // Why a second thread? Pipes have a limited buffer. If we wrote ALL
        // the requests before reading any answer, git would block writing its
        // answers (we aren't reading) while we block writing requests (git
        // isn't reading): a deadlock. So one thread writes while this one
        // reads. `thread::scope` lets that thread borrow `entries`, and
        // guarantees it has finished before the scope ends.
        let mut loaded = 0;
        let result: Result<(), GitError> = thread::scope(|scope| {
            let requests = &entries;
            let writer = scope.spawn(move || -> io::Result<()> {
                let mut out = BufWriter::new(stdin);
                for entry in requests {
                    writeln!(out, "{}", entry.oid)?;
                }
                out.flush() // `stdin` is dropped on return, which closes the pipe
            });

            // `BufReader` wraps a reader and adds `read_line` (read up to the
            // next newline) while still being efficient for big reads.
            let mut reader = BufReader::new(stdout);
            let mut outcome = Ok(());
            for entry in &entries {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match read_object(&mut reader, &entry.oid) {
                    Ok(Some(bytes)) => {
                        // Not valid UTF-8 = binary: skip it, like on disk.
                        if let Ok(text) = String::from_utf8(bytes) {
                            let text = match_disk_line_endings(&dir.join(&entry.path), text);
                            if !on_file(entry.path.clone(), text) {
                                break;
                            }
                            loaded += 1;
                        }
                    }
                    Ok(None) => {} // git doesn't have that object: skip
                    Err(e) => {
                        outcome = Err(e);
                        break;
                    }
                }
            }
            // If we stopped early the writer may be blocked: killing git
            // makes its pipe close, which ends the writer with an error that
            // we don't care about.
            let _ = child.kill();
            let _ = writer.join();
            outcome
        });
        let _ = child.wait();
        result?;
        Ok(loaded)
    }

    // `git ls-tree -r -z -l HEAD`, run inside `dir`: lists the files under
    // `dir` only, with paths relative to `dir`. That is also how a watched
    // subfolder of a bigger repo gets mapped correctly: git does it for us.
    // `-z` separates entries with NUL and doesn't quote odd file names (spaces,
    // unicode); `-l` includes each file's size.
    fn list_tree(
        &self,
        dir: &Path,
        skip: &mut impl FnMut(&Path) -> bool,
    ) -> Result<Vec<TreeEntry>, GitError> {
        let bytes = self.git.run(dir, &["ls-tree", "-r", "-z", "-l", "HEAD"])?;
        let mut entries = Vec::new();
        for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            // Format: "<mode> <type> <object> <size>\t<path>"
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let (meta, path) = (&record[..tab], &record[tab + 1..]);
            let (Ok(meta), Ok(path)) = (std::str::from_utf8(meta), std::str::from_utf8(path))
            else {
                continue; // a file name that isn't UTF-8: skip it
            };
            let fields: Vec<&str> = meta.split_whitespace().collect();
            let [mode, kind, oid, size] = fields[..] else {
                continue;
            };
            // Only regular files: not submodules ("commit") and not symlinks
            // (mode 120000), which the disk walk doesn't follow either.
            if kind != "blob" || mode == "120000" {
                continue;
            }
            if size.parse::<u64>().map_or(true, |n| n > MAX_FILE_SIZE) {
                continue;
            }
            // git always writes `/` between folders. Rebuilding the path
            // part by part uses the system's separator instead (`\` on
            // Windows), so it matches the paths we get from the disk.
            let path: PathBuf = path.split('/').collect();
            if skip(&path) {
                continue;
            }
            entries.push(TreeEntry {
                oid: oid.to_string(),
                path,
            });
        }
        Ok(entries)
    }
}

// Line endings. On Windows git usually stores files with `\n` line endings
// but checks them out with `\r\n` (the `core.autocrlf` setting). The file
// on disk then differs from HEAD on every line even though nobody changed it.
// So if the file on disk uses `\r\n` and HEAD's version has no `\r` at all,
// convert HEAD's version the same way git did when it checked the file out.
// (`git cat-file --filters` would do this for us, but in `--batch` mode it
// reports the wrong size, so we can't use it.)
fn match_disk_line_endings(disk_path: &Path, text: String) -> String {
    if text.contains('\r') || !text.contains('\n') {
        return text;
    }
    // Only the start of the file is needed to see which style it uses.
    let mut start = [0u8; 8192];
    let n = std::fs::File::open(disk_path)
        .and_then(|mut f| std::io::Read::read(&mut f, &mut start))
        .unwrap_or(0);
    if start[..n].windows(2).any(|pair| pair == b"\r\n") {
        text.replace('\n', "\r\n")
    } else {
        text
    }
}

// Read one answer from `git cat-file --batch`:
//     <object> blob <size>\n
//     <size bytes of contents>\n
// or, for an unknown object, just:  <object> missing\n
fn read_object(reader: &mut impl BufRead, expected: &str) -> Result<Option<Vec<u8>>, GitError> {
    let mut header = String::new();
    if reader.read_line(&mut header)? == 0 {
        return Err(GitError::Failed("git ended early".into()));
    }
    let fields: Vec<&str> = header.split_whitespace().collect();
    if fields.first() != Some(&expected) {
        return Err(GitError::Failed(format!("unexpected answer: {header:?}")));
    }
    if fields.get(1) == Some(&"missing") {
        return Ok(None);
    }
    let size: usize = fields
        .get(2)
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| GitError::Failed(format!("bad header: {header:?}")))?;

    // `read_exact` fills the whole buffer or fails.
    let mut contents = vec![0u8; size];
    reader.read_exact(&mut contents)?;
    let mut newline = [0u8; 1]; // every object is followed by one newline
    reader.read_exact(&mut newline)?;
    Ok(Some(contents))
}

// ---- choosing the baseline ----

// The `--baseline` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineMode {
    Auto,
    Git,
    Start,
}

impl BaselineMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(BaselineMode::Auto),
            "git" => Some(BaselineMode::Git),
            "start" => Some(BaselineMode::Start),
            _ => None,
        }
    }
}

// What the worker should use.
#[derive(Debug, Clone)]
pub enum Baseline {
    // Files as they were at launch. `note` says why, if git was wanted but
    // couldn't be used (shown in the status bar).
    Start { note: Option<String> },
    Git(Repo),
}

// Decide the baseline. Errors only happen for an explicit `--baseline git`
// that cannot work; `auto` quietly falls back to `start`.
pub fn resolve(git: &Git, mode: BaselineMode, dir: &Path) -> Result<Baseline, String> {
    if mode == BaselineMode::Start {
        return Ok(Baseline::Start { note: None });
    }
    match (git.discover(dir), mode) {
        (Ok(repo), _) => Ok(Baseline::Git(repo)),
        (Err(e), BaselineMode::Git) => Err(match e {
            GitError::NotARepo => format!(
                "--baseline git: {} is not inside a git repository",
                dir.display()
            ),
            GitError::NoCommits => {
                "--baseline git: the repository has no commits yet, so there is no HEAD to compare with"
                    .to_string()
            }
            e => format!("--baseline git: {e}"),
        }),
        (Err(e), _) => Ok(Baseline::Start {
            note: match e {
                GitError::NotARepo => None, // an ordinary folder: nothing to say
                GitError::NotInstalled => Some("git not found: using start baseline".into()),
                GitError::NoCommits => Some("no commits yet: using start baseline".into()),
                e => Some(format!("{e}: using start baseline")),
            },
        }),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    pub fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    // Skip a test (with a note) when git isn't installed.
    macro_rules! need_git {
        () => {
            if !crate::git::tests::git_available() {
                eprintln!("skipped: git is not on PATH");
                return;
            }
        };
    }
    pub(crate) use need_git;

    // A throw-away folder; removed at the end by the caller.
    pub fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "difftrail-git-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    // Run git in `dir` with a clean, predictable configuration.
    pub fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    // A repo with one commit. Returns its (canonical) root.
    pub fn repo_with_files(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = temp(name);
        git(&dir, &["init", "-q"]);
        for (path, text) in files {
            let full = dir.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        }
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "first"]);
        dir
    }

    fn load(repo: &Repo, dir: &Path) -> Vec<(String, String)> {
        let mut got = Vec::new();
        let stop = AtomicBool::new(false);
        repo.load_head(
            dir,
            |_| false,
            &stop,
            |path, text| {
                // Always `/` between folders, so the tests read the same on
                // Windows (where paths use `\`).
                let name: Vec<_> = path.iter().map(|p| p.to_string_lossy()).collect();
                got.push((name.join("/"), text));
                true
            },
        )
        .unwrap();
        got.sort();
        got
    }

    // On Windows git often checks files out with `\r\n` line endings while
    // HEAD has `\n`. An untouched file must still match HEAD exactly.
    #[test]
    fn head_follows_the_line_endings_on_disk() {
        need_git!();
        let dir = repo_with_files(
            "crlf",
            &[("crlf.txt", "one\ntwo\n"), ("lf.txt", "one\ntwo\n")],
        );
        // Pretend git checked crlf.txt out with Windows line endings.
        fs::write(dir.join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
        let repo = Git::system().discover(&dir).unwrap();
        assert_eq!(
            load(&repo, &dir),
            [
                ("crlf.txt".to_string(), "one\r\ntwo\r\n".to_string()),
                ("lf.txt".to_string(), "one\ntwo\n".to_string()),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_finds_the_root_and_short_head() {
        need_git!();
        let dir = repo_with_files("discover", &[("a.txt", "hi\n")]);
        let repo = Git::system().discover(&dir).unwrap();
        assert_eq!(repo.toplevel, dir);
        assert!((7..=12).contains(&repo.head.len()), "{}", repo.head);
        assert!(repo.head.chars().all(|c| c.is_ascii_hexdigit()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn not_a_repo_and_no_commits() {
        need_git!();
        // GIT_CEILING_DIRECTORIES stops git searching upwards, so a temp
        // folder is "not a repo" even if /tmp happens to be inside one.
        let plain = temp("plain");
        let ceiling = plain.parent().unwrap().to_str().unwrap();
        let g = Git::system().with_env("GIT_CEILING_DIRECTORIES", ceiling);
        assert!(matches!(g.discover(&plain), Err(GitError::NotARepo)));

        git(&plain, &["init", "-q"]);
        assert!(matches!(g.discover(&plain), Err(GitError::NoCommits)));
        let _ = fs::remove_dir_all(&plain);
    }

    #[test]
    fn git_not_installed() {
        let g = Git::with_program("difftrail-no-such-program-xyz");
        let dir = temp("nogit");
        assert!(matches!(g.discover(&dir), Err(GitError::NotInstalled)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_head_including_spaces_unicode_and_nested_paths() {
        need_git!();
        let dir = repo_with_files(
            "load",
            &[
                ("a.txt", "A\n"),
                ("my file.txt", "with spaces\n"),
                ("dir/naïve é.txt", "unicode\n"),
                ("dir/deep/b.rs", "fn b() {}\n"),
                ("bin.dat", "ok\0text-with-nul\n"),
            ],
        );
        // Change the working copy: HEAD must not see it.
        fs::write(dir.join("a.txt"), "CHANGED\n").unwrap();
        let repo = Git::system().discover(&dir).unwrap();
        let got = load(&repo, &dir);
        let names: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            names,
            [
                "a.txt",
                "bin.dat",
                "dir/deep/b.rs",
                "dir/naïve é.txt",
                "my file.txt"
            ]
        );
        assert_eq!(got[0].1, "A\n"); // HEAD's version, not the disk's
        assert_eq!(got[4].1, "with spaces\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_subfolder_of_the_repo_maps_paths_relative_to_it() {
        need_git!();
        let dir = repo_with_files(
            "sub",
            &[
                ("top.txt", "top\n"),
                ("sub/a.txt", "a\n"),
                ("sub/deep/b.txt", "b\n"),
            ],
        );
        let sub = dir.join("sub");
        let repo = Git::system().discover(&sub).unwrap();
        assert_eq!(repo.toplevel, dir); // the repo root is above the watch root
        let got = load(&repo, &sub);
        let names: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["a.txt", "deep/b.txt"]); // no top.txt, no "sub/" prefix
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_ignored_binary_and_large_files() {
        need_git!();
        let big = "x".repeat(1024 * 1024 + 1);
        let dir = temp("skip");
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("keep.txt"), "keep\n").unwrap();
        fs::write(dir.join("skip.txt"), "skipped by the filter\n").unwrap();
        fs::write(dir.join("big.txt"), &big).unwrap();
        fs::write(dir.join("image.bin"), [0xff, 0xfe, 0xfd]).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "x"]);
        let repo = Git::system().discover(&dir).unwrap();
        let mut got = Vec::new();
        repo.load_head(
            &dir,
            |p| p == Path::new("skip.txt"),
            &AtomicBool::new(false),
            |p, _| {
                got.push(p.display().to_string());
                true
            },
        )
        .unwrap();
        assert_eq!(got, ["keep.txt"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn many_big_files_do_not_deadlock_the_pipes() {
        need_git!();
        // ~3 MB of answers: far more than a pipe buffer holds, so reading and
        // writing must really happen at the same time.
        let text = "line of text\n".repeat(800);
        let files: Vec<(String, String)> = (0..300)
            .map(|i| (format!("f{i:03}.txt"), format!("{text}{i}\n")))
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let dir = repo_with_files("many", &refs);
        let repo = Git::system().discover(&dir).unwrap();
        let got = load(&repo, &dir);
        assert_eq!(got.len(), 300);
        for (i, (path, contents)) in got.iter().enumerate() {
            assert_eq!(path, &format!("f{i:03}.txt"));
            assert_eq!(contents, &format!("{text}{i}\n"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stops_early_when_asked() {
        need_git!();
        let dir = repo_with_files(
            "early",
            &[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")],
        );
        let repo = Git::system().discover(&dir).unwrap();
        let mut count = 0;
        let n = repo
            .load_head(
                &dir,
                |_| false,
                &AtomicBool::new(false),
                |_, _| {
                    count += 1;
                    false // "nobody is listening": stop after the first
                },
            )
            .unwrap();
        assert_eq!((count, n), (1, 0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_auto_falls_back_with_the_right_notes() {
        need_git!();
        let plain = temp("res-plain");
        let ceiling = plain.parent().unwrap().to_str().unwrap();
        let g = Git::system().with_env("GIT_CEILING_DIRECTORIES", ceiling);

        // Ordinary folder: start, and nothing to say.
        let b = resolve(&g, BaselineMode::Auto, &plain).unwrap();
        assert!(matches!(b, Baseline::Start { note: None }));
        // Repo without commits: start, with a note.
        git(&plain, &["init", "-q"]);
        let b = resolve(&g, BaselineMode::Auto, &plain).unwrap();
        assert!(matches!(&b, Baseline::Start { note: Some(n) } if n.contains("no commits")));
        // With a commit: git.
        fs::write(plain.join("a.txt"), "a\n").unwrap();
        git(&plain, &["add", "-A"]);
        git(&plain, &["commit", "-q", "-m", "x"]);
        assert!(matches!(
            resolve(&g, BaselineMode::Auto, &plain).unwrap(),
            Baseline::Git(_)
        ));
        // `start` never looks at git.
        assert!(matches!(
            resolve(&g, BaselineMode::Start, &plain).unwrap(),
            Baseline::Start { note: None }
        ));
        let _ = fs::remove_dir_all(&plain);
    }

    #[test]
    fn resolve_without_git_installed() {
        let g = Git::with_program("difftrail-no-such-program-xyz");
        let dir = temp("res-nogit");
        // auto: start, with a note about git.
        let b = resolve(&g, BaselineMode::Auto, &dir).unwrap();
        assert!(matches!(&b, Baseline::Start { note: Some(n) } if n.contains("git not found")));
        // explicit git: a clear error.
        let err = resolve(&g, BaselineMode::Git, &dir).unwrap_err();
        assert!(
            err.contains("--baseline git") && err.contains("not found"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_git_errors_are_clear() {
        need_git!();
        let dir = temp("res-err");
        let ceiling = dir.parent().unwrap().to_str().unwrap();
        let g = Git::system().with_env("GIT_CEILING_DIRECTORIES", ceiling);
        let err = resolve(&g, BaselineMode::Git, &dir).unwrap_err();
        assert!(err.contains("is not inside a git repository"), "{err}");
        assert!(err.contains(dir.to_str().unwrap()), "{err}");
        git(&dir, &["init", "-q"]);
        let err = resolve(&g, BaselineMode::Git, &dir).unwrap_err();
        assert!(err.contains("no commits yet"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn baseline_flag_parsing() {
        assert_eq!(BaselineMode::parse("auto"), Some(BaselineMode::Auto));
        assert_eq!(BaselineMode::parse("git"), Some(BaselineMode::Git));
        assert_eq!(BaselineMode::parse("start"), Some(BaselineMode::Start));
        assert_eq!(BaselineMode::parse("HEAD"), None);
    }

    #[test]
    fn errors_have_readable_messages() {
        assert!(GitError::NotInstalled.to_string().contains("not found"));
        assert!(GitError::NoCommits.to_string().contains("no commits"));
        assert!(GitError::Failed("boom".into()).to_string().contains("boom"));
    }

    // ---- keeping .difftrail/ out of git ----

    fn exclude_file(repo: &Path) -> String {
        fs::read_to_string(repo.join(".git/info/exclude")).unwrap_or_default()
    }

    #[test]
    fn exclude_locally_adds_the_folder_once_and_never_touches_gitignore() {
        need_git!();
        let repo = repo_with_files("exclude-once", &[("a.txt", "x\n")]);
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        let git = Git::system();
        assert!(git.exclude_locally(&repo, ".difftrail").unwrap());
        assert!(!git.exclude_locally(&repo, ".difftrail").unwrap()); // already there
        assert_eq!(exclude_file(&repo).matches("/.difftrail/").count(), 1);
        assert_eq!(
            fs::read_to_string(repo.join(".gitignore")).unwrap(),
            "target/\n"
        );

        // The point of it all: git no longer sees the folder.
        fs::create_dir_all(repo.join(".difftrail/sessions")).unwrap();
        fs::write(repo.join(".difftrail/sessions/x.json"), "{}").unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&out.stdout);
        assert!(!status.contains(".difftrail"), "{status}");
    }

    #[test]
    fn exclude_locally_keeps_existing_lines_even_without_a_final_newline() {
        need_git!();
        let repo = repo_with_files("exclude-keep", &[("a.txt", "x\n")]);
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "# mine\nscratch.txt").unwrap();
        assert!(Git::system().exclude_locally(&repo, ".difftrail").unwrap());
        assert_eq!(exclude_file(&repo), "# mine\nscratch.txt\n/.difftrail/\n");
    }

    #[test]
    fn exclude_locally_anchors_the_pattern_for_a_watched_subfolder() {
        need_git!();
        let repo = repo_with_files("exclude-sub", &[("web/app/a.txt", "x\n")]);
        let sub = repo.join("web/app");
        assert!(Git::system().exclude_locally(&sub, ".difftrail").unwrap());
        assert_eq!(
            exclude_file(&repo).trim_end().lines().last(),
            Some("/web/app/.difftrail/")
        );
        // Only that folder is hidden, not a .difftrail elsewhere in the repo.
        fs::create_dir_all(repo.join(".difftrail")).unwrap();
        fs::write(repo.join(".difftrail/x"), "1").unwrap();
        fs::create_dir_all(sub.join(".difftrail")).unwrap();
        fs::write(sub.join(".difftrail/x"), "1").unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["status", "--porcelain", "-uall"])
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&out.stdout);
        assert!(status.contains("?? .difftrail/x"), "{status}");
        assert!(!status.contains("web/app/.difftrail"), "{status}");
    }

    #[test]
    fn exclude_locally_is_a_quiet_no_op_without_a_repo_or_without_git() {
        need_git!();
        let plain = temp("exclude-plain");
        let git = Git::system().with_env(
            "GIT_CEILING_DIRECTORIES",
            plain.parent().unwrap().to_str().unwrap(),
        );
        assert!(!git.exclude_locally(&plain, ".difftrail").unwrap());
        assert!(!plain.join(".git").exists());
        let missing = Git::with_program("difftrail-no-such-git");
        assert!(!missing.exclude_locally(&plain, ".difftrail").unwrap());
    }
}
