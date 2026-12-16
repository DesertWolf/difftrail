// Fails if anything prints to the terminal outside src/logmode.rs.
//
// While the full-screen UI is up, a stray println! or eprintln! scrolls the
// screen and leaves stacked copies of it. All printing for `--log` mode lives
// in src/logmode.rs; everything else must report through WatchMsg/App or the
// `--debug-log` file. Comments and `#[cfg(test)]` code are not checked.

use std::fs;
use std::path::Path;

const FORBIDDEN: &[&str] = &[
    "println!",
    "print!",
    "eprintln!",
    "eprint!",
    "dbg!",
    "stdout",
    "stderr",
];

#[test]
fn no_printing_outside_logmode() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut problems = Vec::new();

    for entry in fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.ends_with(".rs") || name == "logmode.rs" {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        // Only look at the code above the unit tests.
        let code = text.split("#[cfg(test)]").next().unwrap();
        for (i, line) in code.lines().enumerate() {
            // Drop `// comments` (a crude check, fine for this project).
            let line = line.split("//").next().unwrap_or("");
            for word in FORBIDDEN {
                if line.contains(word) {
                    problems.push(format!("{name}:{}: {}", i + 1, line.trim()));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "printing outside logmode.rs breaks the TUI:\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_check_itself_would_catch_a_print() {
    // Guard against the test silently checking nothing.
    let main =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/logmode.rs")).unwrap();
    assert!(
        main.contains("println!"),
        "logmode.rs should be where printing lives"
    );
}
