# Rewind

Rewind watches a folder while an AI coding partner (Claude Code, opencode,
Warp AI, ...) edits it. Every real change is saved as a snapshot, so you can
review the diffs live as they happen or scroll back through the history.

## Install

**macOS (Homebrew)**

```sh
brew install DesertWolf/tap/rewind
```

To update later, use the full name too:

```sh
brew upgrade DesertWolf/tap/rewind
```

(Homebrew has an unrelated app also called "rewind", so a plain
`brew upgrade rewind` picks that one and fails.)

**macOS or Linux (install script)**

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/DesertWolf/rewind/releases/latest/download/rewind-tui-installer.sh | sh
```

**Windows (PowerShell)**

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/DesertWolf/rewind/releases/latest/download/rewind-tui-installer.ps1 | iex"
```

Or download `rewind-tui-x86_64-pc-windows-msvc.zip` from the
[latest release](https://github.com/DesertWolf/rewind/releases/latest) and put
`rewind.exe` somewhere on your `PATH`. Rewind works best in Windows Terminal.

**Debian / Ubuntu (.deb, x86_64)**

```sh
curl -LO https://github.com/DesertWolf/rewind/releases/latest/download/rewind_amd64.deb
sudo apt install ./rewind_amd64.deb
```

**From source (Rust)**

```sh
cargo install rewind-tui
```

The crate is called `rewind-tui` because `rewind` was taken on crates.io;
every install method gives you the `rewind` command.

## Use

```sh
rewind            # watch the current folder
rewind path/to/project
```

| Option | What it does |
| --- | --- |
| `--log` | print changes to the terminal instead of the full-screen view |
| `--no-diff` | (with `--log`) list changed files without diffs |
| `--baseline auto\|git\|start` | compare against the last git commit, or the files when Rewind started |
| `--turn-gap <seconds>` | how long a pause starts a new "turn" (default 3) |
| `--new` | start a fresh session instead of resuming the last one |
| `--no-save` | keep history in memory only |
| `--max-history-mb <n>` | cap the saved history in `.rewind/` (default 200) |
| `-h`, `--help` | list all options |
| `-V`, `--version` | show the version |

History is saved in a `.rewind/` folder inside the watched folder.

### Reviewing changes

While the AI works, tick off what you've checked:

| Key | What it does |
| --- | --- |
| `m` | mark the selected file as reviewed (press again to undo) |
| `M` | mark every file the AI touched in the current turn |
| `n` | jump to the next file you haven't reviewed yet |

Reviewed files get a green ✓ in the file list, and the list title counts them
(`Changed files 3/7 ✓`). A mark belongs to the exact version you looked at: if
the AI edits the file again, the ✓ goes away on its own, so new changes never
hide behind an old mark. Marks are saved with the session history and come back
when you reopen Rewind. Press `?` in the app for every key.

### Restoring

Press `r` to put the selected file back the way it was at the playhead: the
version you're looking at, or, if the file had already been deleted by then,
its last version before the delete (an undelete). Rewind always asks first,
showing what would change (how many lines, or that it would re-create a
deleted file) and, if the AI still looks mid-edit, a warning that it might
overwrite your restore. Press `y` to go ahead; any other key cancels. The
restore itself is saved as its own snapshot, so the diff header and timeline
show where it came from.

Press `R` to rewind **every** file to the playhead at once. Rewind looks at
each file that changed after the playhead and plans what it would take to put
it back: restore its earlier text, re-create it if it was deleted, or delete it
if it didn't exist yet. Files that already match are skipped. The popup lists
one line per file ("restore +3 -8", "re-create", "delete"), counts the deletions
in red, and shows "... and N more" if the list is long. Press `y` to go ahead;
any other key cancels. Each file gets its own "restored from" snapshot, and if
one file can't be written the rest still go ahead and the failures are listed
at the end.

Tip: put the playhead at the end of a turn with `[` or `]` and press `R` to
undo every turn after it. Changed your mind? A file deleted by `R` shows as
deleted in the diff, and `r` on it brings it back.

### Risky-change flags

Some changes deserve a second look, so Rewind puts a red `!` next to the file
and says why at the top of its diff. Press `!` to jump to the next flagged
file. It flags:

- **Tests**: a test file deleted, tests removed, or tests switched off
  (`#[ignore]`, `it.skip`, `@pytest.mark.skip`, ...)
- **Secrets**: `.env` files, keys and certificates (always, by name), or a
  value that looks like a real secret added to the code: a known token format
  (`sk-…`, `ghp_…`, `github_pat_…`, `AKIA…`, `xoxb-…`, private key blocks), or
  a long, space-free value given to a name like `password`, `token` or
  `api_key`. Just mentioning the word "password" isn't flagged.
- **CI**: GitHub Actions workflows and other pipeline files
- **Dependencies**: `Cargo.toml`, `package.json`, lockfiles, `requirements.txt`, ...
- **Deletions**: a deleted file, or 50 or more lines removed

A flag means "look here", not "this is wrong", and Rewind leans towards
flagging too much rather than too little. Once you've checked a flagged file,
press `d` to dismiss its flags: the `!` turns dim and the reasons stay visible,
marked "(dismissed)". Like review marks, a dismissal belongs to that version of
the file, so a new edit brings the flags back, and dismissals are saved with
the session. In `--log` mode the reasons are printed under each change.

## License

MIT
