// Risky-change flags: changes that deserve a closer look.
//
// An AI partner can quietly do things you'd want to know about: delete a
// failing test instead of fixing the code, touch your `.env`, change CI, add
// a dependency, or throw away a big piece of a file. None of these are wrong
// by themselves, so difftrail doesn't block anything. It just puts a red `!`
// next to the file and says why at the top of the diff.
//
// Everything here is a pure function of a path and a diff: no state, nothing
// on disk, so it is cheap to run every frame and easy to test.
//
// The checks are simple text matching (no regex crate). They will sometimes
// flag something harmless, and sometimes miss something. That's fine: a flag
// says "look here", not "this is bad".

use std::path::Path;

use crate::diff::{FileDiff, LineKind};

// From this many removed lines on, a change counts as a big deletion.
pub const BIG_DELETION: usize = 50;

// Why a change was flagged. Some variants carry a number (how many tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Risk {
    TestFileDeleted,
    TestsRemoved(usize),
    TestsSkipped(usize),
    SecretsFile,
    SecretAdded,
    CiConfig,
    Dependencies,
    FileDeleted,
    BigDeletion(usize),
}

impl Risk {
    // One line for the top of the diff pane.
    pub fn describe(&self) -> String {
        match self {
            Risk::TestFileDeleted => "test file deleted".to_string(),
            Risk::TestsRemoved(n) => format!("{} removed", crate::plural::count(*n, "test")),
            Risk::TestsSkipped(n) => {
                format!(
                    "{} switched off (skip / ignore)",
                    crate::plural::count(*n, "test")
                )
            }
            Risk::SecretsFile => "secrets file: may hold passwords or keys".to_string(),
            Risk::SecretAdded => "looks like a password, key or token was added".to_string(),
            Risk::CiConfig => "CI / build pipeline changed".to_string(),
            Risk::Dependencies => "dependencies changed".to_string(),
            Risk::FileDeleted => "file deleted".to_string(),
            Risk::BigDeletion(n) => format!("big deletion: {n} lines removed"),
        }
    }
}

// Every risk in one change. `deleted` is true when the file existed before
// the change and doesn't after it (the diff then shows all of it as removed).
pub fn assess(path: &Path, diff: &FileDiff, deleted: bool) -> Vec<Risk> {
    let mut risks = Vec::new();
    // A diff with nothing in it (e.g. a file that was only touched) is never risky.
    if diff.added == 0 && diff.removed == 0 && !deleted {
        return risks;
    }
    let is_test = is_test_path(path);

    // Tests. A deleted test file is reported as such; otherwise count test
    // functions that disappeared, and skip / ignore markers that appeared.
    if deleted && is_test {
        risks.push(Risk::TestFileDeleted);
    } else {
        let removed = count_lines(diff, LineKind::Removed, is_test_line);
        let added = count_lines(diff, LineKind::Added, is_test_line);
        if removed > added {
            risks.push(Risk::TestsRemoved(removed - added));
        }
    }
    let skips = count_lines(diff, LineKind::Added, is_skip_line);
    if skips > 0 {
        risks.push(Risk::TestsSkipped(skips));
    }

    // Secrets: the file itself, or something that looks like a key in the new lines.
    if is_secrets_path(path) {
        risks.push(Risk::SecretsFile);
    } else if count_lines(diff, LineKind::Added, looks_like_secret) > 0 {
        risks.push(Risk::SecretAdded);
    }

    if is_ci_path(path) {
        risks.push(Risk::CiConfig);
    }
    if is_dependency_path(path) {
        risks.push(Risk::Dependencies);
    }

    // Deletions. A deleted test file was already reported above.
    if deleted && !is_test {
        risks.push(Risk::FileDeleted);
    } else if !deleted && diff.removed >= BIG_DELETION {
        risks.push(Risk::BigDeletion(diff.removed));
    }
    risks
}

// How many lines of one kind (added or removed) pass the `test` function.
// `fn(&str) -> bool` is the type of a plain function, so we can pass
// `is_test_line` and friends in by name.
fn count_lines(diff: &FileDiff, kind: LineKind, test: fn(&str) -> bool) -> usize {
    diff.hunks
        .iter()
        .flatten() // all hunks' lines, one after another
        .filter(|l| l.kind == kind && test(&l.text))
        .count()
}

// The file name (last part of the path), lower-cased; "" if there is none.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

// The path with `/` between folders on every system, lower-cased.
fn slash_path(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    parts.join("/")
}

// ---- tests ----

pub fn is_test_path(path: &Path) -> bool {
    let name = file_name(path);
    let in_test_folder = path.components().any(|c| {
        let part = c.as_os_str().to_string_lossy().to_lowercase();
        matches!(
            part.as_str(),
            "test" | "tests" | "__tests__" | "spec" | "specs"
        )
    });
    in_test_folder
        || name.starts_with("test_")
        || ["_test.", ".test.", "_spec.", ".spec.", "_tests."]
            .iter()
            .any(|marker| name.contains(marker))
}

// A line that starts a test, in the common languages.
fn is_test_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("#[test]")                       // Rust
        || (t.starts_with("#[") && t.contains("::test")) // Rust: #[tokio::test]
        || t.starts_with("def test_")               // Python
        || t.starts_with("async def test_")
        || t.starts_with("func Test")               // Go
        || t.starts_with("@Test")                   // Java, Kotlin
        || t.starts_with("it(")                     // JavaScript, TypeScript
        || t.starts_with("test(")
        || t.starts_with("it.only(")
        || t.starts_with("test.only(")
}

// A line that switches a test off.
fn is_skip_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("#[ignore")                       // Rust
        || t.starts_with("@pytest.mark.skip")       // Python
        || t.starts_with("@unittest.skip")
        || t.starts_with("@Disabled")               // Java
        || t.starts_with("@Ignore")
        || t.starts_with("xit(")                    // JavaScript
        || t.starts_with("xdescribe(")
        || t.starts_with("it.skip(")
        || t.starts_with("test.skip(")
        || t.starts_with("describe.skip(")
        || t.starts_with("t.Skip(") // Go
}

// ---- secrets ----

pub fn is_secrets_path(path: &Path) -> bool {
    let name = file_name(path);
    // `.env`, `.env.local`, ... but not the example files meant to be shared.
    let env_file = (name == ".env" || name.starts_with(".env."))
        && !["example", "sample", "template", "dist"]
            .iter()
            .any(|safe| name.ends_with(safe));
    let key_file = [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore"]
        .iter()
        .any(|ext| name.ends_with(ext));
    let known = matches!(
        name.as_str(),
        "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa" | ".npmrc" | ".pypirc" | ".netrc"
    );
    let named = name.starts_with("credentials") || name.starts_with("secrets");
    env_file || key_file || known || named
}

// Does an added line seem to contain a real secret? Two ways to tell:
//
//   1. It contains a token in a well-known format: a private key block, an
//      AWS key id, a GitHub / OpenAI / Anthropic / Stripe / Slack / Google /
//      GitLab key. These prefixes are rare in ordinary code, so they're a
//      strong sign.
//   2. A secret-sounding NAME (password, token, api_key, ...) is given a
//      quoted VALUE that looks like a real key or password: no spaces, long
//      enough, and not a placeholder like "your-key-here".
//
// The word "password" on its own (in a comment, an error message, a field
// name) is NOT enough: that's what made ordinary code light up before.
// When in doubt we still lean towards flagging, since a flag can be
// dismissed with `d` but a missed secret can't be taken back.
fn looks_like_secret(line: &str) -> bool {
    has_known_token(line) || has_secret_assignment(line)
}

// The end of a "BEGIN ... PRIVATE KEY" line of a key file. Written in two
// pieces so this source file doesn't contain the marker itself.
const PEM_MARK: &str = concat!("PRIVATE KEY", "-----");

// Token formats: (prefix, how many key characters must follow it).
const TOKEN_PREFIXES: &[(&str, usize)] = &[
    ("ghp_", 30),        // GitHub personal access token (classic)
    ("gho_", 30),        // GitHub OAuth token
    ("ghu_", 30),        // GitHub user-to-server token
    ("ghs_", 30),        // GitHub server-to-server token
    ("ghr_", 30),        // GitHub refresh token
    ("github_pat_", 20), // GitHub fine-grained token
    ("glpat-", 20),      // GitLab
    ("sk-", 20),         // OpenAI, Anthropic (sk-ant-...), and others
    ("sk_live_", 16),    // Stripe
    ("rk_live_", 16),    // Stripe restricted key
    ("xoxb-", 10),       // Slack bot token
    ("xoxp-", 10),       // Slack user token
    ("xoxa-", 10),       // Slack app token
    ("AIza", 30),        // Google API key
];

fn has_known_token(line: &str) -> bool {
    if line.contains(PEM_MARK) || has_aws_key_id(line) {
        return true;
    }
    TOKEN_PREFIXES.iter().any(|(prefix, min)| {
        // `match_indices` finds every place the prefix occurs.
        line.match_indices(prefix).any(|(i, _)| {
            // Count the key characters right after the prefix.
            let key_chars = line[i + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            // The prefix must start a word: "task-runner" is not "sk-".
            let starts_word = line[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            starts_word && key_chars >= *min
        })
    })
}

// AWS access key ids look like `AKIA` + 16 capital letters or digits.
fn has_aws_key_id(line: &str) -> bool {
    line.match_indices("AKIA").any(|(i, _)| {
        let rest = &line[i + 4..];
        rest.len() >= 16
            && rest
                .bytes()
                .take(16)
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    })
}

// Names that hold secrets. Compared with the name lower-cased and `-` turned
// into `_`, so `API-KEY`, `apiKey` and `api_key` all match something here.
const SECRET_NAMES: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "access_key",
    "accesskey",
    "private_key",
    "privatekey",
    "auth_key",
    "credential",
];

// Values that are obviously not real secrets.
const PLACEHOLDERS: &[&str] = &[
    "your",
    "example",
    "sample",
    "changeme",
    "change_me",
    "xxx",
    "***",
    "...",
    "<",
    "${",
    "{{",
    "env(",
    "todo",
    "dummy",
    "placeholder",
    "redacted",
];

// `NAME = "value"`, `NAME: "value"` or `"NAME": "value"` where NAME sounds
// secret and the value looks real.
fn has_secret_assignment(line: &str) -> bool {
    let Some((name, rest)) = split_assignment(line) else {
        return false;
    };
    let name = name.to_lowercase().replace('-', "_");
    if !SECRET_NAMES.iter().any(|s| name.contains(s)) {
        return false;
    }
    match first_quoted(rest) {
        Some(value) => looks_like_a_real_value(value),
        None => false,
    }
}

// Split at the first `=` or `:` that assigns something (not `==`, `::`, `!=`,
// `<=`, `>=`). Returns the NAME just before it (the last word on the left)
// and everything after it.
fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'=' && b != b':' {
            continue;
        }
        let prev = if i > 0 { bytes[i - 1] } else { b' ' };
        let next = bytes.get(i + 1).copied().unwrap_or(b' ');
        let doubled = next == b || prev == b;
        let comparison = b == b'=' && matches!(prev, b'!' | b'<' | b'>');
        if doubled || comparison {
            continue;
        }
        let left = line[..i].trim_end().trim_end_matches(['"', '\'']);
        // The last word on the left: letters, digits, `_`, `-` and `.`.
        // (`char_indices` gives byte positions, and `len_utf8` steps over a
        // whole character: slicing in the middle of `●` would panic.)
        let start = left
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
            .map(|(p, c)| p + c.len_utf8())
            .unwrap_or(0);
        return Some((&left[start..], &line[i + 1..]));
    }
    None
}

// The first "…" or '…' string in `text`.
fn first_quoted(text: &str) -> Option<&str> {
    let start = text.find(['"', '\''])?;
    let quote = text[start..].chars().next()?;
    let inner = &text[start + 1..];
    let end = inner.find(quote)?;
    // In `"a = \"b\""` (a string inside a string) the value ends in `\`.
    Some(inner[..end].trim_end_matches('\\'))
}

// Long enough, no spaces, not a placeholder, and either has a digit or
// symbol mixed in, or is long (20+). "hunter2" is too short; "release notes"
// has a space; "s3cr3t-Passw0rd!" and a 40-character key both count.
fn looks_like_a_real_value(value: &str) -> bool {
    let lower = value.to_lowercase();
    if value.chars().count() < 8
        || value.chars().any(char::is_whitespace)
        || PLACEHOLDERS.iter().any(|p| lower.contains(p))
    {
        return false;
    }
    let has_letter = value.chars().any(|c| c.is_ascii_alphabetic());
    let has_other = value.chars().any(|c| !c.is_ascii_alphabetic());
    (has_letter && has_other) || value.chars().count() >= 20
}

// ---- CI and dependencies ----

pub fn is_ci_path(path: &Path) -> bool {
    let p = slash_path(path);
    let name = file_name(path);
    p.starts_with(".github/workflows/")
        || p.starts_with(".circleci/")
        || p.starts_with(".buildkite/")
        || matches!(
            name.as_str(),
            ".gitlab-ci.yml"
                | ".travis.yml"
                | "jenkinsfile"
                | "azure-pipelines.yml"
                | "bitbucket-pipelines.yml"
        )
}

pub fn is_dependency_path(path: &Path) -> bool {
    let name = file_name(path);
    let exact = matches!(
        name.as_str(),
        "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "package-lock.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lockb"
            | "bun.lock"
            | "pyproject.toml"
            | "poetry.lock"
            | "uv.lock"
            | "pipfile"
            | "pipfile.lock"
            | "setup.py"
            | "go.mod"
            | "go.sum"
            | "gemfile"
            | "gemfile.lock"
            | "composer.json"
            | "composer.lock"
            | "build.gradle"
            | "build.gradle.kts"
            | "pom.xml"
            | "package.swift"
            | "podfile"
            | "podfile.lock"
            | "pubspec.yaml"
            | "mix.exs"
    );
    // requirements.txt, requirements-dev.txt, ...
    let requirements = name.starts_with("requirements") && name.ends_with(".txt");
    exact || requirements || name.ends_with(".csproj")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff_text;

    fn risks(path: &str, old: &str, new: Option<&str>) -> Vec<Risk> {
        let diff = diff_text(old, new.unwrap_or(""));
        assess(Path::new(path), &diff, new.is_none())
    }

    #[test]
    fn an_ordinary_edit_is_not_flagged() {
        assert!(risks("src/main.rs", "fn a() {}\n", Some("fn a() { 1 }\n")).is_empty());
        assert!(risks("README.md", "", Some("# Hi\n")).is_empty());
    }

    #[test]
    fn nothing_changed_means_nothing_flagged() {
        assert!(risks(".env", "A=1\n", Some("A=1\n")).is_empty());
    }

    #[test]
    fn test_files_are_recognised() {
        for p in [
            "tests/cli.rs",
            "src/__tests__/a.js",
            "app/foo_test.go",
            "web/a.test.ts",
            "web/a.spec.js",
            "test_parser.py",
        ] {
            assert!(is_test_path(Path::new(p)), "{p}");
        }
        for p in ["src/main.rs", "src/contest.rs", "latest.txt"] {
            assert!(!is_test_path(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn deleting_a_test_file_or_tests_is_flagged() {
        assert_eq!(risks("tests/cli.rs", "x\n", None), [Risk::TestFileDeleted]);
        let old = "#[test]\nfn a() {}\n\n#[test]\nfn b() {}\n";
        let new = "#[test]\nfn a() {}\n";
        assert_eq!(risks("src/lib.rs", old, Some(new)), [Risk::TestsRemoved(1)]);
        let py_old = "def test_a():\n    pass\ndef test_b():\n    pass\n";
        assert_eq!(risks("t.py", py_old, Some("")), [Risk::TestsRemoved(2)]);
    }

    #[test]
    fn renaming_a_test_is_not_a_removal() {
        let old = "#[test]\nfn a() {}\n";
        let new = "#[test]\nfn a_renamed() {}\n";
        assert!(risks("src/lib.rs", old, Some(new)).is_empty());
    }

    #[test]
    fn switching_tests_off_is_flagged() {
        let old = "#[test]\nfn a() {}\n";
        let new = "#[test]\n#[ignore]\nfn a() {}\n";
        assert_eq!(risks("src/lib.rs", old, Some(new)), [Risk::TestsSkipped(1)]);
        let js = "it.skip('works', () => {});\n";
        assert_eq!(risks("a.test.js", "", Some(js)), [Risk::TestsSkipped(1)]);
    }

    #[test]
    fn secrets_files_are_flagged_but_examples_are_not() {
        for p in [
            ".env",
            "app/.env.local",
            "certs/server.pem",
            "id_rsa",
            "credentials.json",
        ] {
            assert!(is_secrets_path(Path::new(p)), "{p}");
        }
        for p in [
            ".env.example",
            ".env.sample",
            "src/environment.rs",
            "keyboard.rs",
        ] {
            assert!(!is_secrets_path(Path::new(p)), "{p}");
        }
        assert_eq!(risks(".env", "", Some("A=1\n")), [Risk::SecretsFile]);
    }

    // Test secrets are glued together at run time, so this file itself
    // doesn't contain anything that looks like a key.
    fn glue(parts: &[&str]) -> String {
        parts.concat()
    }

    fn secret(line: &str) -> bool {
        risks("src/a.rs", "", Some(&format!("{line}\n"))) == [Risk::SecretAdded]
    }

    #[test]
    fn real_looking_secrets_are_flagged() {
        let found = [
            // Known token formats, wherever they are.
            glue(&["const KEY: &str = \"", "sk_", "live_0123456789abcdef\";"]),
            glue(&[
                "client = Client(\"",
                "sk-",
                "ant-api03-AbCdEf0123456789xyz\")",
            ]),
            glue(&["# token ", "ghp_", "0123456789abcdefghijABCDEFGHIJxyz1"]),
            glue(&["aws_access_key_id = ", "AKIA", "ABCDEFGHIJKLMNOP"]),
            glue(&["-----BEGIN RSA ", "PRIVATE KEY", "-----"]),
            glue(&["SLACK = '", "xoxb-", "1234567890-abcdefghij'"]),
            // A secret-sounding name with a real-looking value.
            glue(&["password = \"", "s3cr3t-Passw0rd!\""]),
            glue(&["DB_PASSWORD: '", "hunter2hunter2'"]),
            glue(&["\"apiKey\": \"", "9f8e7d6c5b4a39281706\","]),
            glue(&["let api_token = \"", "AbCdEfGhIjKlMnOpQrStUv\";"]),
        ];
        for line in &found {
            assert!(secret(line), "should be flagged: {line}");
        }
    }

    #[test]
    fn ordinary_code_that_mentions_secrets_is_not_flagged() {
        let fine = [
            // The word alone: comments, messages, types, fields.
            "// secret sauce",
            "password: String,",
            "let token = next_token(&input);",
            "assert!(screen.contains(\"! secrets file: may hold passwords or keys\"));",
            "Risk::SecretsFile => \"secrets file: may hold passwords or keys\".to_string(),",
            "eprintln!(\"wrong password: try again\");",
            // Values that are too short, have spaces, or are placeholders.
            "let token = \"abc\";",
            "password = \"hunter2\"",
            "API_KEY = \"your-api-key-here\"",
            "secret: \"${SECRET_FROM_ENV}\"",
            "token = \"<paste token here>\"",
            "PASSWORD=\"changeme123\"",
            // Not an assignment to a secret name.
            "if password == \"x9y8z7w6v5\" {",
            "let tokenizer_name = \"bert base\";",
            // Looks like a prefix, but inside another word or too short.
            "let task-runner = 1;",
            "risk-assessment-2026",
        ];
        for line in fine {
            assert!(!secret(line), "should not be flagged: {line}");
        }
    }

    #[test]
    fn difftrails_own_source_is_not_flagged_as_secrets() {
        // `include_str!` pastes a file's text in when the test is built.
        let files = [
            ("src/app.rs", include_str!("app.rs")),
            ("src/main.rs", include_str!("main.rs")),
            ("src/risk.rs", include_str!("risk.rs")),
            ("src/review.rs", include_str!("review.rs")),
            ("src/store.rs", include_str!("store.rs")),
            ("src/ui.rs", include_str!("ui.rs")),
            ("src/logmode.rs", include_str!("logmode.rs")),
        ];
        for (path, text) in files {
            let found = risks(path, "", Some(text));
            assert!(!found.contains(&Risk::SecretAdded), "{path}: {found:?}");
        }
    }

    #[test]
    fn ci_and_dependency_files_are_flagged() {
        assert_eq!(
            risks(".github/workflows/ci.yml", "a\n", Some("b\n")),
            [Risk::CiConfig]
        );
        assert_eq!(risks(".gitlab-ci.yml", "", Some("a\n")), [Risk::CiConfig]);
        for p in [
            "Cargo.toml",
            "web/package.json",
            "requirements-dev.txt",
            "go.sum",
        ] {
            assert_eq!(risks(p, "a\n", Some("b\n")), [Risk::Dependencies], "{p}");
        }
        assert!(!is_ci_path(Path::new("docs/workflows/ci.yml")));
    }

    #[test]
    fn deletions_are_flagged() {
        assert_eq!(risks("src/a.rs", "x\n", None), [Risk::FileDeleted]);
        let big: String = (0..60).map(|i| format!("line {i}\n")).collect();
        assert_eq!(
            risks("src/a.rs", &big, Some("line 0\n")),
            [Risk::BigDeletion(59)]
        );
        let small: String = (0..10).map(|i| format!("line {i}\n")).collect();
        assert!(risks("src/a.rs", &small, Some("")).is_empty());
    }

    #[test]
    fn descriptions_read_well() {
        assert_eq!(Risk::TestsRemoved(1).describe(), "1 test removed");
        assert_eq!(Risk::TestsRemoved(3).describe(), "3 tests removed");
        assert_eq!(
            Risk::BigDeletion(80).describe(),
            "big deletion: 80 lines removed"
        );
    }
}
