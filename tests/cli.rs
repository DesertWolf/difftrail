// Command-line checks that need no watching: bad flags fail fast with a clear
// message instead of starting the UI.
//
// The tests marked `#[cfg(unix)]` run the real program and stop it with
// Ctrl+C, sent as the Unix signal SIGINT by the `kill` command. Windows has no
// `kill` (and no simple way to send Ctrl+C to another program), so those run
// on macOS and Linux only.

use std::process::{Command, Stdio};

fn run(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_difftrail"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn version_and_help_print_and_exit() {
    for flag in ["--version", "-V", "-v", "-version", "version"] {
        let out = Command::new(env!("CARGO_BIN_EXE_difftrail"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            format!("difftrail {}", env!("CARGO_PKG_VERSION"))
        );
    }
    for flag in ["--help", "-h"] {
        let out = Command::new(env!("CARGO_BIN_EXE_difftrail"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage: difftrail"), "{stdout}");
        assert!(stdout.contains("--baseline"), "{stdout}");
    }
}

#[test]
fn bad_arguments_get_plain_error_messages() {
    for (args, expect) in [
        (&["--frobnicate"][..], "unknown option '--frobnicate'"),
        (
            &["no-such-folder-xyz"][..],
            "folder not found: no-such-folder-xyz",
        ),
        (&["Cargo.toml"][..], "not a folder:"),
        (&[".", "src"][..], "only one folder"),
    ] {
        let (ok, stderr) = run(args);
        assert!(!ok, "{args:?} should fail");
        assert!(stderr.starts_with("difftrail: "), "{args:?}: {stderr}");
        assert!(stderr.contains(expect), "{args:?}: {stderr}");
        // No Rust debug output like `Os { code: 2, ... }`.
        assert!(!stderr.contains("Os {"), "{args:?}: {stderr}");
    }
}

#[test]
fn turn_gap_needs_a_valid_number_of_seconds() {
    for (args, expect) in [
        (&["--turn-gap"][..], "needs a number"),
        (&["--turn-gap", "abc"][..], "not a number"),
        (&["--turn-gap", "-2"][..], "not a valid duration"),
        (&["--turn-gap", "NaN"][..], "not a valid duration"),
        (&["--turn-gap", "1e400"][..], "not a valid duration"),
    ] {
        let (ok, stderr) = run(args);
        assert!(!ok, "{args:?} should fail");
        assert!(stderr.contains("--turn-gap"), "{args:?}: {stderr}");
        assert!(stderr.contains(expect), "{args:?}: {stderr}");
    }
}

#[test]
fn baseline_flag_is_validated() {
    for (args, expect) in [
        (&["--baseline"][..], "needs auto, git or start"),
        (&["--baseline", "HEAD"][..], "not one of auto, git, start"),
    ] {
        let (ok, stderr) = run(args);
        assert!(!ok, "{args:?} should fail");
        assert!(stderr.contains(expect), "{args:?}: {stderr}");
    }
}

#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn git_ok() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn explicit_git_baseline_outside_a_repo_is_a_clear_error() {
    if !git_ok() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("difftrail-cli-norepo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dunce::canonicalize(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_difftrail"))
        .args(["--baseline", "git"])
        .arg(&dir)
        // Stop git looking above the temp folder, wherever it lives.
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--baseline git"), "{stderr}");
    assert!(
        stderr.contains("is not inside a git repository"),
        "{stderr}"
    );
    assert!(stderr.contains(dir.to_str().unwrap()), "{stderr}");

    // `auto` and `start` are fine in the same folder.
    for mode in ["auto", "start"] {
        let child = Command::new(env!("CARGO_BIN_EXE_difftrail"))
            .args(["--log", "--new", "--baseline", mode])
            .arg(&dir)
            .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(700));
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{mode}: {stdout}");
        assert!(stdout.contains("(baseline start)"), "{mode}: {stdout}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn log_mode_reports_the_head_baseline_in_a_repo() {
    if !git_ok() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("difftrail-cli-repo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dunce::canonicalize(&dir).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args([
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "commit.gpgsign=false"
                ])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "x"]);

    for (mode, expect) in [
        ("auto", "(baseline HEAD "),
        ("git", "(baseline HEAD "),
        ("start", "(baseline start)"),
    ] {
        let child = Command::new(env!("CARGO_BIN_EXE_difftrail"))
            .args(["--log", "--new", "--baseline", mode])
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(700));
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Baseline: 1 file"), "{mode}: {stdout}");
        assert!(stdout.contains(expect), "{mode}: {stdout}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- saving and resuming ----

// Run `difftrail --log` on `dir` with extra flags. `during` runs while it is
// up (after the first scan). Returns everything it printed.
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn log_run(dir: &std::path::Path, flags: &[&str], during: impl FnOnce()) -> String {
    let child = Command::new(env!("CARGO_BIN_EXE_difftrail"))
        .arg("--log")
        .args(flags)
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    during();
    std::thread::sleep(std::time::Duration::from_millis(700));
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("difftrail-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dunce::canonicalize(&dir).unwrap()
}

#[test]
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn history_survives_a_restart_and_offline_edits_are_found() {
    let dir = temp_dir("resume");
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();

    let first = log_run(&dir, &[], || {
        std::fs::write(dir.join("a.txt"), "two\n").unwrap()
    });
    assert!(first.contains("#1 "), "{first}");
    assert!(
        first.contains("Recorded 1 snapshot across 1 file"),
        "{first}"
    );
    assert!(dir.join(".difftrail/objects").is_dir());

    // Edits while difftrail is closed.
    std::fs::write(dir.join("a.txt"), "three\n").unwrap();
    std::fs::write(dir.join("b.txt"), "new\n").unwrap();
    let second = log_run(&dir, &[], || {});
    assert!(
        second.contains("Resumed: 2 changes while closed"),
        "{second}"
    );
    assert!(second.contains("(while closed)"), "{second}");
    // The old snapshot is still there, and the two new ones come after it.
    assert!(
        second.contains("Recorded 3 snapshots across 2 files"),
        "{second}"
    );
    assert!(
        !second.contains("Baseline:"),
        "a resumed run reads no baseline: {second}"
    );

    // Nothing changed this time: the same three, no new offline ones.
    let third = log_run(&dir, &[], || {});
    assert!(third.contains("Resumed: 0 changes while closed"), "{third}");
    assert!(
        third.contains("Recorded 3 snapshots across 2 files"),
        "{third}"
    );

    // --new ignores what was saved.
    let fresh = log_run(&dir, &["--new"], || {});
    assert!(fresh.contains("Baseline: 2 files"), "{fresh}");
    assert!(fresh.contains("Recorded 0 snapshots"), "{fresh}");
    assert_eq!(
        std::fs::read_dir(dir.join(".difftrail/sessions"))
            .unwrap()
            .count(),
        2
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn no_save_writes_nothing_and_resumes_nothing() {
    let dir = temp_dir("nosave");
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    let out = log_run(&dir, &["--no-save"], || {
        std::fs::write(dir.join("a.txt"), "two\n").unwrap()
    });
    assert!(out.contains("Recorded 1 snapshot across 1 file"), "{out}");
    assert!(
        !dir.join(".difftrail").exists(),
        "--no-save must not create .difftrail/"
    );
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");

    // Even when a saved session exists, --no-save starts empty and leaves it alone.
    log_run(&dir, &[], || {});
    let sessions = std::fs::read_dir(dir.join(".difftrail/sessions"))
        .unwrap()
        .count();
    let out = log_run(&dir, &["--no-save"], || {});
    assert!(out.contains("Baseline: 1 file"), "{out}");
    assert_eq!(
        std::fs::read_dir(dir.join(".difftrail/sessions"))
            .unwrap()
            .count(),
        sessions
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn history_flags_are_validated_and_the_cap_prunes_old_sessions() {
    for (args, expect) in [
        (&["--max-history-mb"][..], "needs a number"),
        (&["--max-history-mb", "lots"][..], "not a whole number"),
    ] {
        let (ok, stderr) = run(args);
        assert!(!ok);
        assert!(stderr.contains(expect), "{args:?}: {stderr}");
    }

    let dir = temp_dir("prune");
    std::fs::write(dir.join("a.txt"), "x".repeat(2000) + "\n").unwrap();
    log_run(&dir, &["--new"], || {});
    log_run(&dir, &["--new"], || {});
    assert_eq!(
        std::fs::read_dir(dir.join(".difftrail/sessions"))
            .unwrap()
            .count(),
        2
    );
    // A cap of 0 MB: everything but the session being started goes.
    let out = log_run(&dir, &["--new", "--max-history-mb", "0"], || {});
    assert!(out.contains("removed 2 old sessions"), "{out}");
    assert_eq!(
        std::fs::read_dir(dir.join(".difftrail/sessions"))
            .unwrap()
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(unix)] // stops difftrail with `kill -INT` (see the top of the file)
fn a_git_repo_gets_difftrail_added_to_its_exclude_file_once() {
    if !git_ok() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = temp_dir("exclude");
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    let first = log_run(&dir, &["--baseline", "start"], || {});
    assert!(
        first.contains("added .difftrail/ to .git/info/exclude"),
        "{first}"
    );
    let second = log_run(&dir, &["--baseline", "start"], || {});
    assert!(
        !second.contains("added .difftrail/"),
        "told only once: {second}"
    );
    let exclude = std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
    assert_eq!(exclude.matches("/.difftrail/").count(), 1, "{exclude}");
    assert!(!dir.join(".gitignore").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
