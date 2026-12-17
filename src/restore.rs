// The restore feature (`r` in the app): putting an earlier version of a file
// back on disk. What text to restore comes from History (see snapshot.rs);
// this module only has to get it onto disk safely, and to read what is there
// right now so the app can decide what pressing `r` would actually do.

use std::fs;
use std::io;
use std::path::{Component, Path};

// What is at `root/rel` right now, read fresh: it may differ from what
// History remembers (someone could have edited it outside Rewind).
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

// Put `text` at `root/rel`, overwriting whatever is there (or creating it).
//
// - `rel` must stay inside `root`: an absolute path or one with a `..` part
//   is refused. (snapshots.jsonl is a plain text file; a hand edit of it
//   could otherwise point a restore outside the watched folder.)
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
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to restore outside the watched folder: {}",
                rel.display()
            ),
        ));
    }
    let target = root.join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name to restore"))?
        .to_os_string();
    tmp_name.push(".rewind-restore.tmp");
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
            "rewind-restore-{name}-{}-{:?}",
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
}
