// Risky-change flags: changes that deserve a closer look.
//
// An AI partner can quietly do things you'd want to know about: delete a
// failing test instead of fixing the code, touch your `.env`, change CI, add
// a dependency, or throw away a big piece of a file. None of these are wrong
// by themselves, so Rewind doesn't block anything. It just puts a red `!`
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

// A line that seems to contain a secret: a private key, an AWS key id, or
// something like `api_key = "…"` with a long quoted value.
fn looks_like_secret(line: &str) -> bool {
    if line.contains("PRIVATE KEY-----") {
        return true;
    }
    if has_aws_key_id(line) {
        return true;
    }
    let lower = line.to_lowercase();
    let names = [
        "password", "passwd", "secret", "api_key", "apikey", "api-key", "token",
    ];
    let has_name = names.iter().any(|n| lower.contains(n));
    let has_assign = lower.contains('=') || lower.contains(':');
    has_name && has_assign && longest_quoted(line) >= 12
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

// The length of the longest "…" or '…' string on the line.
fn longest_quoted(line: &str) -> usize {
    let mut longest = 0;
    for quote in ['"', '\''] {
        // Splitting on the quote: the odd-numbered pieces are inside quotes.
        for (i, piece) in line.split(quote).enumerate() {
            if i % 2 == 1 {
                longest = longest.max(piece.chars().count());
            }
        }
    }
    longest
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

    #[test]
    fn a_secret_pasted_into_code_is_flagged() {
        let key = "const API_KEY: &str = \"sk_live_0123456789abcdef\";\n";
        assert_eq!(risks("src/a.rs", "", Some(key)), [Risk::SecretAdded]);
        let aws = "aws_access_key_id = AKIAABCDEFGHIJKLMNOP\n";
        assert_eq!(risks("conf.ini", "", Some(aws)), [Risk::SecretAdded]);
        let pem = "-----BEGIN RSA PRIVATE KEY-----\n";
        assert_eq!(risks("notes.txt", "", Some(pem)), [Risk::SecretAdded]);
        // A short or missing value is not a secret.
        for line in [
            "password: String,\n",
            "let token = \"abc\";\n",
            "// secret sauce\n",
        ] {
            assert!(risks("src/a.rs", "", Some(line)).is_empty(), "{line}");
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
