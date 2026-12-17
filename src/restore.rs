// The restore feature (`r` in the app): putting an earlier version of a file
// back on disk. What text to restore comes from History (see snapshot.rs);
// this module only has to get it onto disk safely, and to read what is there
// right now so the app can decide what pressing `r` would actually do.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::diff::diff_text;
use crate::snapshot::History;

// What is at `root/rel` right now, read fresh: it may differ from what
// History remembers (someone could have edited it outside difftrail).
pub enum OnDisk {
    Missing,
    // Couldn't be read as text: binary, not UTF-8, a permissions error, ...
    // Too varied to tell apart here, and `r` treats them the same anyway.
    Unreadable,
    Text(String),
}

pub fn read(root: &Path, rel: &Path) -> OnDisk {
    match fs::read(root.join(rel)) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => OnDisk::Text(text),
            Err(_) => OnDisk::Unreadable,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => OnDisk::Missing,
        Err(_) => OnDisk::Unreadable,
    }
}

// The safety check shared by `write_file` and `delete_file`: `rel` must stay
// inside the watched folder, so an absolute path or one with a `..` part is
// refused. (snapshots.jsonl is a plain text file; a hand edit of it could
// otherwise point a restore outside the watched folder.)
fn check_inside(rel: &Path) -> io::Result<()> {
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to restore outside the watched folder: {}",
                rel.display()
            ),
        ));
    }
    Ok(())
}

// Delete `root/rel` (used by `R` for files that did not exist yet at the
// playhead). Same path safety as `write_file`. A file that is already gone
// is fine: the goal ("it isn't there") is already true. Folders left empty
// are not removed.
pub fn delete_file(root: &Path, rel: &Path) -> io::Result<()> {
    check_inside(rel)?;
    match fs::remove_file(root.join(rel)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// ---- planning `R` (rewind every file) ----

// What rewinding one file would do to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    // The file exists and its text differs: this many lines come back / go away.
    Restore { added: usize, removed: usize },
    // The file is missing now but existed at the playhead.
    Recreate,
    // The file exists but can't be read as text (binary, ...): replace it.
    Overwrite,
    // The file did not exist yet at the playhead, so it goes away.
    Delete,
}

impl Change {
    // The short words shown in the confirmation popup.
    pub fn label(&self) -> String {
        match self {
            Change::Restore { added, removed } => format!("restore +{added} -{removed}"),
            Change::Recreate => "re-create".to_string(),
            Change::Overwrite => "overwrite".to_string(),
            Change::Delete => "delete".to_string(),
        }
    }
}

// One file `R` plans to touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub path: PathBuf,
    // The text to put back, or `None` if the file should be deleted.
    pub target: Option<String>,
    pub change: Change,
}

// Work out what `R` would do, without touching anything. This is a "pure"
// function: the same inputs always give the same answer, which makes it easy
// to test. Inputs: the history, the playhead's snapshot id, and a way to read
// what is on disk right now (`read_disk`, a closure: a small inline function
// passed in; the app gives it `read`, the tests give it a fake).
//
// A file is a candidate if it has at least one snapshot AFTER the playhead.
// Its target is what it looked like at the playhead (`None` = it did not
// exist). Files that already match their target are left out. The result is
// sorted by path.
pub fn plan_rewind(
    history: &History,
    playhead_id: usize,
    read_disk: impl Fn(&Path) -> OnDisk,
) -> Vec<PlannedFile> {
    // A BTreeSet keeps each path once, in sorted order.
    let touched_later: BTreeSet<&Path> = history
        .snapshots
        .iter()
        .filter(|s| s.id > playhead_id)
        .map(|s| s.path.as_path())
        .collect();

    let mut plan = Vec::new();
    for path in touched_later {
        let target = history.contents_at(path, playhead_id);
        let change = match (read_disk(path), target) {
            // Already the way we want it: nothing to do.
            (OnDisk::Text(now), Some(want)) if now == want => continue,
            (OnDisk::Missing, None) => continue,
            (OnDisk::Text(now), Some(want)) => {
                let d = diff_text(&now, want);
                Change::Restore {
                    added: d.added,
                    removed: d.removed,
                }
            }
            (OnDisk::Missing, Some(_)) => Change::Recreate,
            (OnDisk::Unreadable, Some(_)) => Change::Overwrite,
            // Exists (readable or not) but should not: delete it.
            (OnDisk::Text(_) | OnDisk::Unreadable, None) => Change::Delete,
        };
        plan.push(PlannedFile {
            path: path.to_path_buf(),
            target: target.map(|t| t.to_string()),
            change,
        });
    }
    plan
}

// Put `text` at `root/rel`, overwriting whatever is there (or creating it).
//
// - `rel` must stay inside `root` (see `check_inside`).
// - Missing parent folders are created: undeleting a file whose folder is
//   also gone needs this.
// - The write is atomic: a temp file is written next to the target, then
//   renamed into place, so nobody ever sees a half-written file. The temp
//   name ends in ".tmp", which the watcher already ignores as a temp file
//   (see `rules::is_temp_name`), so this write never shows up as a change
//   of its own.
// - If `rel` already exists, its permissions (a script's executable bit,
//   say) are copied onto the new file before the rename.
pub fn write_file(root: &Path, rel: &Path, text: &str) -> io::Result<()> {
    check_inside(rel)?;
    let target = root.join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name to restore"))?
        .to_os_string();
    tmp_name.push(".difftrail-restore.tmp");
    let tmp = target.with_file_name(tmp_name);

    fs::write(&tmp, text)?;
    // Keep the file's own permissions if it had any (e.g. `chmod +x`).
    if let Ok(meta) = fs::metadata(&target) {
        fs::set_permissions(&tmp, meta.permissions())?;
    }
    fs::rename(&tmp, &target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "difftrail-restore-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_and_overwrites_a_file() {
        let root = temp("write");
        write_file(&root, Path::new("a.txt"), "hello\n").unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "hello\n");
        write_file(&root, Path::new("a.txt"), "bye\n").unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "bye\n");
        // No stray temp file left behind.
        let left = fs::read_dir(&root).unwrap().count();
        assert_eq!(left, 1);
    }

    #[test]
    fn creates_missing_parent_folders() {
        let root = temp("parents");
        write_file(&root, Path::new("sub/deep/new.txt"), "hi\n").unwrap();
        assert_eq!(
            fs::read_to_string(root.join("sub/deep/new.txt")).unwrap(),
            "hi\n"
        );
    }

    #[test]
    fn refuses_escaping_paths() {
        let root = temp("escape");
        assert!(write_file(&root, Path::new("../evil.txt"), "x").is_err());
        assert!(write_file(&root, Path::new("sub/../../evil.txt"), "x").is_err());
        #[cfg(unix)]
        assert!(write_file(&root, Path::new("/etc/evil.txt"), "x").is_err());
        #[cfg(windows)]
        assert!(write_file(&root, Path::new(r"C:\evil.txt"), "x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("exec");
        write_file(&root, Path::new("run.sh"), "#!/bin/sh\necho old\n").unwrap();
        let path = root.join("run.sh");
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();

        write_file(&root, Path::new("run.sh"), "#!/bin/sh\necho new\n").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(fs::read_to_string(&path).unwrap(), "#!/bin/sh\necho new\n");
    }

    #[test]
    fn reading_tells_missing_text_and_unreadable_apart() {
        let root = temp("read");
        assert!(matches!(
            read(&root, Path::new("gone.txt")),
            OnDisk::Missing
        ));
        fs::write(root.join("a.txt"), "hi\n").unwrap();
        assert!(matches!(read(&root, Path::new("a.txt")), OnDisk::Text(t) if t == "hi\n"));
        fs::write(root.join("bin.dat"), [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            read(&root, Path::new("bin.dat")),
            OnDisk::Unreadable
        ));
    }

    #[test]
    fn delete_removes_a_file_and_a_missing_file_is_fine() {
        let root = temp("delete");
        fs::write(root.join("a.txt"), "x").unwrap();
        delete_file(&root, Path::new("a.txt")).unwrap();
        assert!(!root.join("a.txt").exists());
        // Already gone: still Ok.
        delete_file(&root, Path::new("a.txt")).unwrap();
        delete_file(&root, Path::new("no/such/dir/b.txt")).unwrap();
    }

    #[test]
    fn delete_refuses_escaping_paths() {
        let root = temp("delete-escape");
        let outside = root.parent().unwrap().join("difftrail-delete-victim.txt");
        fs::write(&outside, "keep me").unwrap();
        let rel = Path::new("../difftrail-delete-victim.txt");
        assert!(delete_file(&root, rel).is_err());
        assert!(delete_file(&root, Path::new("sub/../../x.txt")).is_err());
        #[cfg(unix)]
        assert!(delete_file(&root, &outside).is_err()); // absolute
        assert!(outside.exists(), "the file outside must survive");
        let _ = fs::remove_file(&outside);
    }

    // ---- plan_rewind ----

    use std::collections::HashMap;

    // A fake disk for the planner: path -> text. Missing from the map = missing.
    fn fake_disk(files: &[(&str, &str)]) -> impl Fn(&Path) -> OnDisk {
        let map: HashMap<PathBuf, String> = files
            .iter()
            .map(|(p, t)| (PathBuf::from(p), t.to_string()))
            .collect();
        move |p: &Path| match map.get(p) {
            Some(t) => OnDisk::Text(t.clone()),
            None => OnDisk::Missing,
        }
    }

    // start: mod.txt "v0", gone.txt "was here"
    // #1 mod.txt "v1"   <- the playhead in these tests
    // #2 mod.txt "v2", #3 new.txt created, #4 gone.txt deleted
    fn planned_history() -> History {
        let mut h = History::new();
        h.set_start(PathBuf::from("mod.txt"), "v0\n".into());
        h.set_start(PathBuf::from("gone.txt"), "was here\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("mod.txt"), Some("v1\n".into())); // #1
        h.record(Path::new("mod.txt"), Some("v2\n".into())); // #2
        h.record(Path::new("new.txt"), Some("n\n".into())); // #3
        h.record(Path::new("gone.txt"), None); // #4
        h
    }

    #[test]
    fn plan_covers_modified_created_and_deleted_files() {
        let h = planned_history();
        let disk = fake_disk(&[("mod.txt", "v2\n"), ("new.txt", "n\n")]);
        let plan = plan_rewind(&h, 1, disk);
        let got: Vec<(&str, Option<&str>, Change)> = plan
            .iter()
            .map(|f| {
                (
                    f.path.to_str().unwrap(),
                    f.target.as_deref(),
                    f.change.clone(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                // deleted after the playhead: re-create from the launch version
                ("gone.txt", Some("was here\n"), Change::Recreate),
                // modified after the playhead: back to v1
                (
                    "mod.txt",
                    Some("v1\n"),
                    Change::Restore {
                        added: 1,
                        removed: 1
                    }
                ),
                // created after the playhead: delete
                ("new.txt", None, Change::Delete),
            ]
        );
    }

    #[test]
    fn plan_skips_files_that_already_match() {
        let h = planned_history();
        // Everything already looks like it did at #1.
        let disk = fake_disk(&[("mod.txt", "v1\n"), ("gone.txt", "was here\n")]);
        assert_eq!(plan_rewind(&h, 1, disk), vec![]);
    }

    #[test]
    fn plan_ignores_files_not_touched_after_the_playhead() {
        let h = planned_history();
        // At the newest snapshot nothing comes after it: nothing to plan.
        let disk = fake_disk(&[("mod.txt", "edited outside\n")]);
        assert_eq!(plan_rewind(&h, 4, disk), vec![]);
    }

    #[test]
    fn plan_overwrites_unreadable_files_and_deletes_unreadable_new_ones() {
        let h = planned_history();
        let plan = plan_rewind(&h, 1, |_: &Path| OnDisk::Unreadable);
        let changes: Vec<Change> = plan.into_iter().map(|f| f.change).collect();
        assert_eq!(
            changes,
            vec![Change::Overwrite, Change::Overwrite, Change::Delete]
        );
    }
}
