// Which files do we ignore? Two layers:
//   1. Temp files that editors create while saving (`foo.txt.tmp`, `.foo.swp`,
//      `foo~`, `4913`, ...). These are never real changes.
//   2. Ignore rules: .gitignore, .git/info/exclude and a project-level
//      `.rewindignore` (same syntax as .gitignore), using the `ignore` crate
//      that ripgrep is built on. `.git/` and `.rewind/` are always ignored.
//
// The baseline walk uses `ignore::WalkBuilder` (it applies the rules itself).
// For live file events we check one path at a time, so `Rules` below applies
// the same files by hand.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{Match, WalkBuilder};

// Folders that are never reported, whatever the ignore files say.
// (`.rewind/` doesn't exist yet; it is reserved for Rewind's own data.)
const ALWAYS_IGNORED: &[&str] = &[".git", ".rewind"];
const PROJECT_IGNORE_FILE: &str = ".rewindignore";

// True for the temp/backup file names editors and tools create mid-save.
pub fn is_temp_name(name: &str) -> bool {
    name.ends_with(".tmp")
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with('~')
        || name.starts_with(".#")
        || name == "4913" // vim's "can I write here?" probe file
        || is_numbered_tmp(name)
}

// `foo.tmp.12345` (the tool appends a number after `.tmp.`).
fn is_numbered_tmp(name: &str) -> bool {
    // `rsplit_once` splits at the LAST ".tmp.": ("foo", "12345").
    match name.rsplit_once(".tmp.") {
        Some((_, digits)) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

fn is_always_ignored(name: &str) -> bool {
    ALWAYS_IGNORED.contains(&name)
}

// Walk `root` and call `visit` for every file that is not ignored.
//
// `WalkBuilder` uses the *builder pattern*: you create a builder, call
// methods that each change one setting and return the builder (so calls chain
// with dots), and finish with `.build()`. It's how Rust code makes things
// with many optional settings, since functions can't have default arguments.
pub fn walk_files(root: &Path, mut visit: impl FnMut(PathBuf)) {
    let walker = WalkBuilder::new(root)
        .hidden(false) // dotfiles are normal files for us (.env, .eslintrc...)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false) // your personal global ignore isn't this project's
        .parents(false) // don't read ignore files above the project folder
        .require_git(false) // honour .gitignore even without a .git folder
        .follow_links(false) // so symlink loops can't trap us
        .add_custom_ignore_filename(PROJECT_IGNORE_FILE)
        // `filter_entry` takes a closure that decides, per entry, whether to
        // look at it (and, for folders, whether to go inside).
        .filter_entry(|entry| {
            // `to_str` can fail for odd file names, so `is_none_or` keeps
            // them (we are only trying to drop the always-ignored folders).
            entry
                .file_name()
                .to_str()
                .is_none_or(|name| !is_always_ignored(name))
        })
        .build();

    // The walker is an iterator of `Result`s: an entry can fail (permissions,
    // a file vanishing mid-walk). We skip those instead of stopping.
    for entry in walker.flatten() {
        let is_file = entry.file_type().is_some_and(|t| t.is_file());
        if is_file && !entry.file_name().to_str().is_some_and(is_temp_name) {
            visit(entry.into_path());
        }
    }
}

// Checks single paths (from file events) against the same ignore files.
pub struct Rules {
    root: PathBuf,
    // One parsed ignore file set per folder, loaded on first use. `None`
    // means "this folder has no ignore rules". Behind this cache, a busy
    // build folder doesn't mean re-reading .gitignore thousands of times.
    cache: HashMap<PathBuf, Option<Gitignore>>,
}

impl Rules {
    pub fn new(root: &Path) -> Self {
        Rules {
            root: root.to_path_buf(),
            cache: HashMap::new(),
        }
    }

    // Should we skip this path? `rel` is relative to the root.
    pub fn is_ignored(&mut self, rel: &Path) -> bool {
        // Editing an ignore file changes the rules: forget what we cached.
        if let Some(name) = rel.file_name().and_then(|n| n.to_str())
            && (name == ".gitignore" || name == PROJECT_IGNORE_FILE || name == "exclude")
        {
            self.cache.clear();
        }

        let names: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
        // A path with non-UTF-8 parts can't be matched; skip it quietly.
        if names.len() != rel.iter().count() {
            return true;
        }
        if names.iter().any(|n| is_always_ignored(n)) {
            return true;
        }
        if names.last().is_some_and(|n| is_temp_name(n)) {
            return true;
        }

        // A file is ignored if it, or any folder above it, is ignored. Walk
        // down from the root: at each step ask the rules of every folder
        // above (the deepest folder's rules win, like git does).
        let mut dir = self.root.clone();
        let mut dirs: Vec<PathBuf> = vec![dir.clone()];
        for (i, name) in names.iter().enumerate() {
            let path = dir.join(name);
            let is_last = i + 1 == names.len();
            // Folders above the last part are folders by definition; for the
            // last part we ask the file system (a deleted path says "no").
            let is_dir = !is_last || path.is_dir();
            if self.ignored_here(&dirs, &path, is_dir) {
                return true;
            }
            dir = path;
            dirs.push(dir.clone());
        }
        false
    }

    // Do the rules in `dirs` (outermost first) ignore `path`?
    fn ignored_here(&mut self, dirs: &[PathBuf], path: &Path, is_dir: bool) -> bool {
        for dir in dirs.iter().rev() {
            // `entry().or_insert_with()` = "use the cached value, or compute
            // and store it". The closure only runs on a cache miss.
            let rules = self
                .cache
                .entry(dir.clone())
                .or_insert_with(|| load_rules(dir, dir == &self.root));
            let Some(rules) = rules else { continue };
            match rules.matched(path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false, // `!pattern` un-ignores it
                Match::None => {}
            }
        }
        false
    }
}

// Read the ignore files that live in `dir`. At the project root that also
// means `.git/info/exclude` and `.rewindignore`.
fn load_rules(dir: &Path, is_root: bool) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(dir);
    let mut found = false;
    let mut files = vec![dir.join(".gitignore"), dir.join(PROJECT_IGNORE_FILE)];
    if is_root {
        files.push(dir.join(".git").join("info").join("exclude"));
    }
    for file in files {
        // `add` returns an error for a file that is missing or has a bad line;
        // either way we just carry on with the rest.
        if file.is_file() && builder.add(&file).is_none() {
            found = true;
        }
    }
    if found { builder.build().ok() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn temp_names() {
        for name in [
            "a.tmp",
            "a.swp",
            "a.swx",
            "a~",
            ".#a",
            "4913",
            "foo.txt.tmp.12345",
            ".a.swp",
        ] {
            assert!(is_temp_name(name), "{name} should be temp");
        }
        for name in [
            "a.txt",
            "tmp",
            "a.tmpl",
            "4914",
            "x.tmp.abc",
            "x.tmp.",
            "main.rs",
            "a.tmp.1.txt",
        ] {
            assert!(!is_temp_name(name), "{name} should be kept");
        }
    }

    fn project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rewind-rules-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::create_dir_all(dir.join("build")).unwrap();
        fs::create_dir_all(dir.join(".git/info")).unwrap();
        fs::write(dir.join(".gitignore"), "*.log\nbuild/\n!keep.log\n").unwrap();
        fs::write(dir.join(".rewindignore"), "secret.txt\n").unwrap();
        fs::write(dir.join(".git/info/exclude"), "excluded.txt\n").unwrap();
        fs::write(dir.join("sub/.gitignore"), "local.txt\n").unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn rules_match_gitignore_exclude_rewindignore_and_nested_files() {
        let root = project();
        let mut rules = Rules::new(&root);
        for ignored in [
            "debug.log",
            "sub/deep/x.log",
            "build/out.txt", // inside an ignored folder
            "secret.txt",    // .rewindignore
            "excluded.txt",  // .git/info/exclude
            "sub/local.txt", // nested .gitignore
            ".git/HEAD",
            ".rewind/data",
            "sub/.git/x",
            "foo.txt.tmp",
        ] {
            assert!(rules.is_ignored(Path::new(ignored)), "{ignored}");
        }
        for kept in [
            "main.rs",
            "keep.log", // un-ignored by `!keep.log`
            "sub/main.rs",
            "local.txt", // the nested rule only applies under sub/
            "a/secret.rs",
        ] {
            assert!(!rules.is_ignored(Path::new(kept)), "{kept}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn editing_gitignore_takes_effect() {
        let root = project();
        let mut rules = Rules::new(&root);
        assert!(!rules.is_ignored(Path::new("notes.md")));
        fs::write(root.join(".gitignore"), "notes.md\n").unwrap();
        // The event for the .gitignore edit itself clears the cache.
        rules.is_ignored(Path::new(".gitignore"));
        assert!(rules.is_ignored(Path::new("notes.md")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_skips_ignored_and_temp_files_but_keeps_dotfiles() {
        let root = project();
        for f in [
            "keep.rs",
            "debug.log",
            "build/out.txt",
            "secret.txt",
            "excluded.txt",
            "sub/local.txt",
            "sub/ok.txt",
            ".env",
            "a.swp",
        ] {
            fs::write(root.join(f), "x").unwrap();
        }
        let mut found = Vec::new();
        walk_files(&root, |p| {
            found.push(p.strip_prefix(&root).unwrap().display().to_string())
        });
        found.sort();
        assert_eq!(
            found,
            [
                ".env",
                ".gitignore",
                ".rewindignore",
                "keep.rs",
                "sub/.gitignore",
                "sub/ok.txt"
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }
}
