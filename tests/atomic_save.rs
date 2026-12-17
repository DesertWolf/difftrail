// End-to-end test of "atomic saves": editors and AI tools write a temp file
// and then rename it over the real one. difftrail must record only the real file,
// never the temp names, and must not crash on files that vanish instantly.
//
// This runs the real `difftrail --log` binary on a temp folder and reads what it
// prints, so it exercises the worker thread, the debounce and the ignore rules
// exactly as a user would.

// These tests stop `difftrail` with Ctrl+C, sent as the Unix signal SIGINT by
// the `kill` command. Windows has no `kill` (and no simple way to send Ctrl+C
// to another program), so they run on macOS and Linux only.
#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

fn temp_project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("difftrail-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dunce::canonicalize(&dir).unwrap()
}

// Start `difftrail --log --no-diff <dir>`, run `act`, stop it with Ctrl+C
// (SIGINT) and return (stdout, stderr, exit success).
fn run_difftrail(dir: &PathBuf, act: impl FnOnce()) -> (String, String, bool) {
    let out = dir.with_extension("out");
    let err = dir.with_extension("err");
    let child = Command::new(env!("CARGO_BIN_EXE_difftrail"))
        .args(["--log", "--no-diff"])
        .arg(dir)
        .stdout(fs::File::create(&out).unwrap())
        .stderr(fs::File::create(&err).unwrap())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    sleep(Duration::from_millis(1000)); // let the baseline finish
    act();
    sleep(Duration::from_millis(1000)); // let the debounce fire
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait_with_output().unwrap().status;
    (
        fs::read_to_string(&out).unwrap(),
        fs::read_to_string(&err).unwrap(),
        status.success(),
    )
}

// The paths on lines like `#3 22:07:25 modified foo.txt +1 -1`.
fn snapshot_paths(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|l| l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().nth(3))
        .collect()
}

#[test]
fn atomic_saves_record_only_the_real_file() {
    let dir = temp_project("atomic");
    fs::write(dir.join("foo.txt"), "version 0\n").unwrap();

    let (stdout, stderr, ok) = run_difftrail(&dir, || {
        // 20 quick atomic saves: write a temp file, rename it over foo.txt.
        for round in 1..=20 {
            let tmp = dir.join("foo.txt.tmp");
            fs::write(&tmp, format!("version {round}\n")).unwrap();
            fs::rename(&tmp, dir.join("foo.txt")).unwrap();
        }
        // A file that exists for less than 10 ms.
        fs::write(dir.join("blink.txt"), "gone soon\n").unwrap();
        sleep(Duration::from_millis(5));
        fs::remove_file(dir.join("blink.txt")).unwrap();

        // Other editors' temp files. They are left in place (not deleted), so
        // they would be recorded if the temp-name filter did not skip them.
        for name in [
            ".foo.txt.swp",
            ".foo.txt.swx",
            "foo.txt~",
            ".#foo.txt",
            "4913",
            "foo.txt.tmp.8841",
            "left-behind.tmp",
        ] {
            fs::write(dir.join(name), "temp\n").unwrap();
        }
    });

    assert!(
        ok,
        "difftrail should exit cleanly\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!stderr.contains("panicked"), "panic!\n{stderr}");
    assert!(!stderr.contains("watch error"), "{stderr}");

    let paths = snapshot_paths(&stdout);
    assert!(
        !paths.is_empty(),
        "foo.txt changes should be recorded:\n{stdout}"
    );
    assert!(
        paths.iter().all(|p| *p == "foo.txt"),
        "only foo.txt may be recorded, got {paths:?}\n{stdout}"
    );
    // The final version is what ends up recorded; the 20 rapid saves were
    // coalesced, so there are at least one and at most 20 snapshots.
    assert!(paths.len() <= 20, "{paths:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn gitignore_and_difftrailignore_are_respected_end_to_end() {
    let dir = temp_project("ignore");
    fs::write(dir.join(".gitignore"), "*.log\nbuild/\n").unwrap();
    fs::write(dir.join(".difftrailignore"), "private.txt\n").unwrap();
    fs::create_dir_all(dir.join("build")).unwrap();
    fs::write(dir.join("old.log"), "x\n").unwrap();

    let (stdout, stderr, ok) = run_difftrail(&dir, || {
        fs::write(dir.join("old.log"), "changed\n").unwrap(); // ignored
        fs::write(dir.join("build/out.txt"), "x\n").unwrap(); // ignored folder
        fs::write(dir.join("private.txt"), "x\n").unwrap(); // .difftrailignore
        fs::write(dir.join("visible.txt"), "x\n").unwrap();
    });
    assert!(ok, "{stdout}\n{stderr}");
    assert_eq!(snapshot_paths(&stdout), ["visible.txt"], "{stdout}");
    // The baseline counts only .gitignore, .difftrailignore (the two ignore files
    // themselves) - not old.log.
    assert!(stdout.contains("Baseline: 2 files"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
}
