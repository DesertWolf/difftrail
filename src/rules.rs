// Which files do we ignore? Two layers:
//   1. Temp files that editors create while saving (`foo.txt.tmp`, `.foo.swp`,
//      `foo~`, `4913`, ...). These are never real changes.
//   2. Ignore rules: .gitignore, .git/info/exclude and a project-level
//      `.difftrailignore` (same syntax as .gitignore), using the `ignore` crate
//      that ripgrep is built on. `.git/` and `.difftrail/` are always ignored.
//
// Extra rules that apply when the project has no .gitignore of its own:
// `target/` and `node_modules/` are skipped (they are huge and never what you
// want to review). A project that has a .gitignore is in charge of its own
// list. Your global git excludes file (`core.excludesFile`, or
// `~/.config/git/ignore`) is read too.
//
// The baseline walk uses `ignore::WalkBuilder` (it applies the rules itself).
// For live file events we check one path at a time, so `Rules` below applies
// the same files by hand.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{Match, WalkBuilder};

// Folders that are never reported, whatever the ignore files say.
// (`.difftrail/` doesn't exist yet; it is reserved for difftrail's own data.)
// `.rewind` is where history lived before the rename (see store.rs).
const ALWAYS_IGNORED: &[&str] = &[".git", ".difftrail", ".rewind"];
pub const PROJECT_IGNORE_FILE: &str = ".difftrailignore";
// Folders skipped when the project folder has no .gitignore.
const DEFAULT_IGNORED_DIRS: &[&str] = &["target", "node_modules"];

fn has_gitignore(root: &Path) -> bool {
    root.join(".gitignore").is_file()
}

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
//
// `use_global` says whether to read the user's global git excludes. (Tests
// pass false so they don't depend on whoever runs them.)
pub fn walk_files(root: &Path, use_global: bool, mut visit: impl FnMut(PathBuf)) {
    // No .gitignore in the project: fall back to skipping target/ and
    // node_modules/. Worked out once, then captured by the closure below.
    let use_defaults = !has_gitignore(root);
    let walker = WalkBuilder::new(root)
        .hidden(false) // dotfiles are normal files for us (.env, .eslintrc...)
        .git_ignore(true)
        .git_exclude(true)
        // `ignore` finds the global file itself: `core.excludesFile` from your
        // git config, else `~/.config/git/ignore`.
        .git_global(use_global)
        .parents(false) // don't read ignore files above the project folder
        .require_git(false) // honour .gitignore even without a .git folder
        .follow_links(false) // so symlink loops can't trap us
        .add_custom_ignore_filename(PROJECT_IGNORE_FILE)
        // `filter_entry` takes a closure that decides, per entry, whether to
        // look at it (and, for folders, whether to go inside).
        // `move` gives the closure its own copy of `use_defaults` (a bool is
        // copied, not borrowed): the walker keeps the closure beyond this
        // function's local variables.
        .filter_entry(move |entry| {
            // `to_str` can fail for odd file names; we keep those (we are
            // only trying to drop the folders we know about).
            let Some(name) = entry.file_name().to_str() else {
                return true;
            };
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            let default_skip = use_defaults && is_dir && DEFAULT_IGNORED_DIRS.contains(&name);
            !is_always_ignored(name) && !default_skip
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
    // Is there a .gitignore in the root? (Worked out lazily; forgotten when
    // an ignore file changes.)
    has_gitignore: Option<bool>,
    // The user's global git excludes, if any. Lowest priority.
    global: Option<Gitignore>,
}

impl Rules {
    // `use_global`: also apply the user's global git excludes file.
    pub fn new(root: &Path, use_global: bool) -> Self {
        // `Gitignore::global()` returns the parsed file plus an optional
        // error; a missing file is simply an empty rule set.
        let global = use_global.then(|| Gitignore::global().0);
        Rules {
            root: root.to_path_buf(),
            cache: HashMap::new(),
            has_gitignore: None,
            global,
        }
    }

    // Should we skip this path? `rel` is relative to the root.
    pub fn is_ignored(&mut self, rel: &Path) -> bool {
        // Editing an ignore file changes the rules: forget what we cached.
        if let Some(name) = rel.file_name().and_then(|n| n.to_str())
            && (name == ".gitignore" || name == PROJECT_IGNORE_FILE || name == "exclude")
        {
            self.cache.clear();
            self.has_gitignore = None;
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
        let root = &self.root;
        let use_defaults = !*self
            .has_gitignore
            .get_or_insert_with(|| has_gitignore(root));
        let mut dir = self.root.clone();
        let mut dirs: Vec<PathBuf> = vec![dir.clone()];
        for (i, name) in names.iter().enumerate() {
            let path = dir.join(name);
            let is_last = i + 1 == names.len();
            // Folders above the last part are folders by definition; for the
            // last part we ask the file system (a deleted path says "no").
            let is_dir = !is_last || path.is_dir();
            if use_defaults && is_dir && DEFAULT_IGNORED_DIRS.contains(name) {
                return true;
            }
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
        // Nothing in the project decided: ask the global excludes file.
        match &self.global {
            Some(global) => global.matched(path, is_dir).is_ignore(),
            None => false,
        }
    }
}

// Read the ignore files that live in `dir`. At the project root that also
// means `.git/info/exclude` and `.difftrailignore`.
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

    // A relative path with `/` between folders on every system, so the
    // expected names in these tests read the same on Windows.
    fn slash(path: &Path) -> String {
        let parts: Vec<_> = path.iter().map(|p| p.to_string_lossy()).collect();
        parts.join("/")
    }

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
            "difftrail-rules-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::create_dir_all(dir.join("build")).unwrap();
        fs::create_dir_all(dir.join(".git/info")).unwrap();
        fs::write(dir.join(".gitignore"), "*.log\nbuild/\n!keep.log\n").unwrap();
        fs::write(dir.join(".difftrailignore"), "secret.txt\n").unwrap();
        fs::write(dir.join(".git/info/exclude"), "excluded.txt\n").unwrap();
        fs::write(dir.join("sub/.gitignore"), "local.txt\n").unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    #[test]
    fn rules_match_gitignore_exclude_difftrailignore_and_nested_files() {
        let root = project();
        let mut rules = Rules::new(&root, false);
        for ignored in [
            "debug.log",
            "sub/deep/x.log",
            "build/out.txt", // inside an ignored folder
            "secret.txt",    // .difftrailignore
            "excluded.txt",  // .git/info/exclude
            "sub/local.txt", // nested .gitignore
            ".git/HEAD",
            ".difftrail/data",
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
        let mut rules = Rules::new(&root, false);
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
        walk_files(&root, false, |p| {
            found.push(slash(p.strip_prefix(&root).unwrap()))
        });
        found.sort();
        assert_eq!(
            found,
            [
                ".difftrailignore",
                ".env",
                ".gitignore",
                "keep.rs",
                "sub/.gitignore",
                "sub/ok.txt"
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    // A project folder with no .gitignore at all.
    fn bare_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "difftrail-bare-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(dir.join("web/node_modules/pkg")).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    #[test]
    fn without_a_gitignore_target_and_node_modules_are_skipped() {
        let root = bare_project();
        let mut rules = Rules::new(&root, false);
        for ignored in [
            "target/debug/difftrail",
            "node_modules/pkg/index.js",
            "web/node_modules/pkg/index.js", // at any depth
            "target",
        ] {
            assert!(rules.is_ignored(Path::new(ignored)), "{ignored}");
        }
        for kept in [
            "src/main.rs",
            "targets.txt",
            "my_target/x",
            "node_modules.md",
        ] {
            assert!(!rules.is_ignored(Path::new(kept)), "{kept}");
        }

        for f in [
            "target/debug/a",
            "node_modules/pkg/b",
            "web/node_modules/pkg/c",
            "keep.rs",
        ] {
            fs::write(root.join(f), "x").unwrap();
        }
        let mut found = Vec::new();
        walk_files(&root, false, |p| {
            found.push(slash(p.strip_prefix(&root).unwrap()))
        });
        assert_eq!(found, ["keep.rs"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_gitignore_takes_over_the_default_list() {
        let root = bare_project();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let mut rules = Rules::new(&root, false);
        // The project says nothing about target/, so it is NOT skipped now.
        assert!(!rules.is_ignored(Path::new("target/debug/difftrail")));
        assert!(rules.is_ignored(Path::new("a.log")));
        fs::write(root.join("target/debug/a"), "x").unwrap();
        let mut found = Vec::new();
        walk_files(&root, false, |p| {
            found.push(slash(p.strip_prefix(&root).unwrap()))
        });
        found.sort();
        assert_eq!(found, [".gitignore", "target/debug/a"]);

        // Adding a .gitignore while running switches the rules over, and
        // removing it switches back (the event on the file clears the cache).
        let mut rules = Rules::new(&root, false);
        assert!(!rules.is_ignored(Path::new("target/x")));
        fs::remove_file(root.join(".gitignore")).unwrap();
        rules.is_ignored(Path::new(".gitignore"));
        assert!(rules.is_ignored(Path::new("target/x")));
        let _ = fs::remove_dir_all(&root);
    }
}
