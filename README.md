# difftrail

**A live, scrubbable timeline of everything your AI coding partner changes.**

difftrail sits in a terminal next to Claude Code, opencode, Warp AI, Cursor or
any other agent. Every time a file really changes, difftrail saves a snapshot and
shows you the diff. Watch the edits roll in live, or scrub back through the
session like a video to see exactly what happened, when, and in what order.
Tick off what you've reviewed, get warned about risky changes, and put any file
(or the whole project) back the way it was a few minutes ago.

<!--
  DEMO GIF GOES HERE. Record one (see docs/recording-a-demo.md), save it as
  docs/demo.gif, then replace this comment with:
  ![difftrail showing an AI agent's edits live](docs/demo.gif)
-->

- **Live view**: diffs appear as the AI saves files, no git commands needed.
- **Timeline**: step or jump through every snapshot with the arrow keys.
- **Turns**: edits are grouped into "turns" (bursts of work), so you can review
  one step of the AI at a time.
- **Review marks**: mark files as reviewed; a new edit clears the mark by itself.
- **Risk flags**: deleted tests, secrets, CI files, dependency changes and big
  deletions get a red `!`.
- **Restore**: undo one file, or rewind every file to any point in the timeline.
- **History on disk**: close it, reopen it, and the session is still there.
- **Works with any agent**: it watches the files, so there's nothing to plug in.

## Install

**macOS (Homebrew)**

```sh
brew install DesertWolf/tap/difftrail
```

Update later with `brew upgrade difftrail`.

**macOS or Linux (install script)**

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/DesertWolf/difftrail/releases/latest/download/difftrail-installer.sh | sh
```

**Debian / Ubuntu (.deb, x86_64)**

```sh
curl -LO https://github.com/DesertWolf/difftrail/releases/latest/download/difftrail_amd64.deb
sudo apt install ./difftrail_amd64.deb
```

**Windows (PowerShell)**

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/DesertWolf/difftrail/releases/latest/download/difftrail-installer.ps1 | iex"
```

Or download `difftrail-x86_64-pc-windows-msvc.zip` from the
[latest release](https://github.com/DesertWolf/difftrail/releases/latest) and put
`difftrail.exe` somewhere on your `PATH`. difftrail works best in Windows Terminal.

**From source (Rust)**

```sh
cargo install --git https://github.com/DesertWolf/difftrail
```

Every install method gives you the `difftrail` command. Check it worked with
`difftrail --version`.

## Quick start

1. Open a terminal in your project and start difftrail:

   ```sh
   cd my-project
   difftrail
   ```

2. In another terminal (or your editor), start your AI agent as usual and ask
   it to change something.
3. Watch the changes appear. The newest snapshot is always shown while you're
   **live**.
4. Press `←` to step back in time (this pauses live), `[` and `]` to jump
   between turns, and `End` to go live again.
5. Press `m` on each file you've checked, `!` to jump to anything flagged, and
   `?` for every key.

In a git project, difftrail compares against your last commit, so you also see
what was already changed before you started. Otherwise it compares against the
files as they were when difftrail started.

Not in the mood for a full-screen app? `difftrail --log` prints each change to
the terminal instead.

## Keys

| Key | What it does |
| --- | --- |
| `↑` `↓` | select a file |
| `←` `→` | step back / forward one snapshot |
| `Shift+←` `Shift+→`, `H` | jump 10 snapshots back / forward |
| `Home` | first snapshot (pauses live) |
| `End`, `L` | newest snapshot, back to live |
| `[` `]` | previous / next turn |
| `j` `k` `g` | scroll the diff down / up / to the top (`PgDn` `PgUp`: by 10) |
| `v` | compare mode: this step, this turn, or the whole session |
| `m` | mark the file reviewed (press again to undo) |
| `M` | mark every file in the current turn reviewed |
| `n` | next file you haven't reviewed |
| `!` | next flagged file |
| `d` | dismiss the selected file's flags |
| `r` | restore the selected file to the playhead (asks first) |
| `R` | rewind every file to the playhead (asks first) |
| `Tab` | show / hide the file list (narrow terminals) |
| `?` | help |
| `q`, `Esc`, `Ctrl+C` | quit |

## Options

```sh
difftrail                    # watch the current folder
difftrail path/to/project    # watch another folder
```

| Option | What it does |
| --- | --- |
| `--log` | print changes to the terminal instead of the full-screen view |
| `--no-diff` | (with `--log`) list changed files without diffs |
| `--baseline auto\|git\|start` | compare against the last git commit, or the files when difftrail started |
| `--turn-gap <seconds>` | how long a pause starts a new "turn" (default 3) |
| `--new` | start a fresh session instead of resuming the last one |
| `--no-save` | keep history in memory only |
| `--max-history-mb <n>` | cap the saved history in `.difftrail/` (default 200) |
| `-h`, `--help` | list all options |
| `-V`, `--version` | show the version (also `-v`, `-version`, or just `difftrail version`) |

History is saved in a `.difftrail/` folder inside the watched folder. In a git
project, difftrail adds it to `.git/info/exclude` so it never shows up in
`git status`. To hide files from difftrail, list them in a `.difftrailignore`
file (same format as `.gitignore`); everything in `.gitignore` is skipped too.

## How it works

### Turns

AI agents work in bursts: edit, edit, edit, pause, think, edit again. difftrail
starts a new **turn** after a short pause (3 seconds by default,
`--turn-gap` to change it), so each turn is roughly one step of the AI's work.
`[` and `]` jump between turns, and `v` switches the diff between "this
snapshot", "this whole turn" and "the whole session".

### Reviewing changes

Reviewed files get a green ✓ in the file list, and the list title counts them
(`Changed files 3/7 ✓`). A mark belongs to the exact version you looked at: if
the AI edits the file again, the ✓ goes away on its own, so new changes never
hide behind an old mark. Marks are saved with the session.

### Risky-change flags

Some changes deserve a second look, so difftrail puts a red `!` next to the file
and says why at the top of its diff. It flags:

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

A flag means "look here", not "this is wrong", and difftrail leans towards
flagging too much rather than too little. Press `d` once you've checked a
flagged file: the `!` turns dim and the reasons stay visible, marked
"(dismissed)". A new edit brings the flags back. In `--log` mode the reasons
are printed under each change.

### Restoring

`r` puts the selected file back the way it was at the playhead: the version
you're looking at, or, if the file had been deleted by then, its last version
before the delete. `R` does the same for **every** file that changed after the
playhead: it restores older text, re-creates deleted files, and deletes files
that didn't exist yet.

Both ask first. The popup shows what would change (lines added and removed,
files re-created or deleted) and warns you if the AI still looks mid-edit.
Press `y` to go ahead; any other key cancels. Every restore is saved as its own
snapshot, so you can undo it the same way.

Tip: put the playhead at the end of a turn with `[` and press `R` to throw
away everything the AI did after it.

## How it compares

There are a few other tools in this space, each with a different focus:

| Tool | Focus |
| --- | --- |
| **difftrail** | A timeline you can scrub, live or after the fact, with turns, review marks, risk flags and restore. Works with any agent, no setup. |
| [kizu](https://github.com/annenpolka/kizu) | Live diff with inline review comments that are fed back to Claude Code through hooks. |
| [diffpane](https://github.com/Astro-Han/diffpane) | A minimal, zero-config live diff pane for AI coding agents. |
| [agentdiff](https://github.com/codeprakhar25/agentdiff) | Records which AI agent wrote which line, in git (provenance rather than live review). |
| `git diff` / your editor | Shows where you are now, but not the order things happened in or what changed and then changed back. |

If you want to talk back to the agent from the diff, kizu is worth a look. If
you want to see *how* the code got where it is, step by step, and undo any
step, that's what difftrail is for.

## Contributing

Bug reports and ideas are welcome in
[Issues](https://github.com/DesertWolf/difftrail/issues). To build it yourself:

```sh
git clone https://github.com/DesertWolf/difftrail
cd difftrail
cargo test
cargo run -- path/to/some/project
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to send a change,
[CHANGELOG.md](CHANGELOG.md) for what's new in each version, and
[RELEASING.md](RELEASING.md) for how releases are made.

## Used to be called Rewind

difftrail was called Rewind before version 0.4.0. If you used Rewind:

- Uninstall it (`brew uninstall DesertWolf/tap/rewind`, or delete the `rewind`
  binary) and install difftrail as above.
- Your history comes with you: the first time difftrail opens a project, it
  renames the old `.rewind/` folder to `.difftrail/`.
- Rename any `.rewindignore` file to `.difftrailignore` (difftrail reminds you).

## License

MIT
