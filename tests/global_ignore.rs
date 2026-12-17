// The user's global git excludes file must be honoured:
//   1. the file named by `core.excludesFile` in ~/.gitconfig, or
//   2. if that isn't set, ~/.config/git/ignore.
// Each test runs the real binary with HOME pointing at a throw-away folder,
// so it never depends on (or touches) the real machine's git setup.

// These tests stop `difftrail` with Ctrl+C, sent as the Unix signal SIGINT by
// the `kill` command. Windows has no `kill` (and no simple way to send Ctrl+C
// to another program), so they run on macOS and Linux only.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("difftrail-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dunce::canonicalize(&dir).unwrap()
}

// Run `difftrail --log --no-diff` on `project` with the given HOME, do `act`,
// stop it with SIGINT and return what it printed.
fn run(project: &Path, home: &Path, act: impl FnOnce()) -> String {
    let out = project.with_extension("out");
    let child = Command::new(env!("CARGO_BIN_EXE_difftrail"))
        .args(["--log", "--no-diff"])
        .arg(project)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_CONFIG_GLOBAL")
        .stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    sleep(Duration::from_millis(1000));
    act();
    sleep(Duration::from_millis(1000));
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    child.wait_with_output().unwrap();
    fs::read_to_string(&out).unwrap()
}

fn snapshot_paths(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|l| l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().nth(3))
        .collect()
}

// Shared checks: `*.secret` is excluded globally; `plain.txt` is not.
fn check(project: &Path, home: &Path) {
    fs::write(project.join("old.secret"), "x\n").unwrap();
    fs::write(project.join("plain.txt"), "x\n").unwrap();
    let stdout = run(project, home, || {
        fs::write(project.join("new.secret"), "x\n").unwrap();
        fs::write(project.join("old.secret"), "changed\n").unwrap();
        fs::write(project.join("new.txt"), "x\n").unwrap();
    });
    assert_eq!(snapshot_paths(&stdout), ["new.txt"], "{stdout}");
    // Baseline: only plain.txt (old.secret was excluded).
    assert!(stdout.contains("Baseline: 1 file"), "{stdout}");
}

#[test]
fn core_excludes_file_from_gitconfig_is_read() {
    let home = temp_dir("home-config");
    let project = temp_dir("proj-config");
    let excludes = home.join("my-global-excludes");
    fs::write(&excludes, "*.secret\n").unwrap();
    fs::write(
        home.join(".gitconfig"),
        format!("[core]\n\texcludesFile = {}\n", excludes.display()),
    )
    .unwrap();
    check(&project, &home);
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&project);
}

#[test]
fn falls_back_to_config_git_ignore() {
    let home = temp_dir("home-fallback");
    let project = temp_dir("proj-fallback");
    fs::create_dir_all(home.join(".config/git")).unwrap();
    fs::write(home.join(".config/git/ignore"), "*.secret\n").unwrap();
    check(&project, &home);
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&project);
}

#[test]
fn without_any_global_file_nothing_extra_is_ignored() {
    let home = temp_dir("home-none");
    let project = temp_dir("proj-none");
    fs::write(project.join("old.secret"), "x\n").unwrap();
    let stdout = run(&project, &home, || {
        fs::write(project.join("new.secret"), "x\n").unwrap();
    });
    assert_eq!(snapshot_paths(&stdout), ["new.secret"], "{stdout}");
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&project);
}
