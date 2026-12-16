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
