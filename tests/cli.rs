// Command-line checks that need no watching: bad flags fail fast with a clear
// message instead of starting the UI.

use std::process::{Command, Stdio};

fn run(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rewind"))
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

fn git_ok() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn explicit_git_baseline_outside_a_repo_is_a_clear_error() {
    if !git_ok() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("rewind-cli-norepo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rewind"))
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
        let child = Command::new(env!("CARGO_BIN_EXE_rewind"))
            .args(["--log", "--baseline", mode])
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
fn log_mode_reports_the_head_baseline_in_a_repo() {
    if !git_ok() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("rewind-cli-repo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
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
        let child = Command::new(env!("CARGO_BIN_EXE_rewind"))
            .args(["--log", "--baseline", mode])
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
        assert!(stdout.contains("Baseline: 1 files"), "{mode}: {stdout}");
        assert!(stdout.contains(expect), "{mode}: {stdout}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
