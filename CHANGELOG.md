# Changelog

All notable changes to difftrail are listed here, newest first.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and difftrail uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.4.0] - 2026-12-17

### Changed

- **Rewind is now difftrail.** The old name clashed with another app (Rewind
  AI, which also has a Homebrew cask called `rewind`). The command, crate,
  Homebrew formula and `.deb` are all called `difftrail` now.
- The history folder is now `.difftrail/` and the ignore file is
  `.difftrailignore`. An existing `.rewind/` folder is renamed the first time
  difftrail opens the project, so your old sessions carry over. If a
  `.rewindignore` is left over, difftrail reminds you to rename it.
- The README was rewritten for new users, with a "Used to be called Rewind"
  section on how to switch.

### Added

- `-v`, `-version` and a bare `difftrail version` print the version, as well
  as `--version` and `-V`.
- A guide to recording a demo GIF (`docs/recording-a-demo.md`).

## [0.3.0] - 2026-12-17

### Added

- **Restore a file** (`r`): put the selected file back the way it was at the
  playhead, or bring it back if it was deleted. A popup shows what will change
  and asks first.
- **Rewind everything** (`R`): put every file that changed after the playhead
  back to that point. The popup lists each file (deletions in red) and asks
  first.
- Restores are saved as their own snapshots, labeled "restored from", so the
  timeline and `--log` show where they came from.

## [0.2.0] - 2026-12-17

### Added

- **Review marks**: `m` marks the selected file reviewed, `M` marks every file
  in the current turn, and `n` jumps to the next file you haven't reviewed.
  A new edit to a file clears its mark by itself. Marks are saved with the
  session.
- **Risk flags**: files get a red `!` when a change deletes or skips tests,
  touches secrets files or pastes in a real-looking secret, edits CI pipeline
  files, changes dependencies or lockfiles, deletes a file, or deletes 50 or
  more lines. The reasons appear above the diff, `!` jumps to the next flagged
  file, and `--log` prints them too.
- `d` dismisses the selected file's flags (until the file changes again).

### Changed

- The secret check only flags known token formats (such as `sk-`, `ghp_`,
  `AKIA`, private key blocks) or a secret-sounding name set to a real-looking
  value, so ordinary code that mentions "password" no longer lights up.

## [0.1.1] - 2026-12-17

### Added

- `--version` / `-V` and `--help` / `-h`.

### Changed

- Errors are plain messages (for example `folder not found: X`) with exit
  code 1, instead of Rust's debug output.
- Unknown options, or a second folder, are now errors instead of being
  silently ignored.
- Install docs: Homebrew needs the full name (`DesertWolf/tap/...`), because
  Homebrew has a different app with the same short name.

## [0.1.0] - 2026-12-17

The first release.

### Added

- **Live view**: diffs appear as soon as a file really changes, with no git
  commands needed.
- **Timeline**: step, jump and scrub back through every snapshot; `End` goes
  back to live.
- **Turns**: edits are grouped into bursts of work (a new turn after a short
  pause, `--turn-gap` to change it); `[` and `]` jump between turns, and `v`
  compares one step, one turn or the whole session.
- **Git baseline**: in a git project, changes are compared against the last
  commit (`--baseline auto|git|start`).
- **History on disk** in `.rewind/` (now `.difftrail/`), resumed the next time
  you open the project. Edits made while it was closed show up as "while
  closed" snapshots. Options `--new`, `--no-save` and `--max-history-mb`.
- `--log` mode, which prints each change to the terminal instead of the
  full-screen view.
- Packages for macOS (Apple Silicon and Intel), Linux (x86_64 and arm64) and
  Windows, a Homebrew tap, shell and PowerShell installers, and a `.deb`.

### Fixed

- On Linux, projects with a `.gitignore` recorded no changes.
- On Windows, untouched files no longer show as fully changed because of line
  endings.

[Unreleased]: https://github.com/DesertWolf/difftrail/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/DesertWolf/difftrail/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/DesertWolf/difftrail/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/DesertWolf/difftrail/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/DesertWolf/difftrail/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/DesertWolf/difftrail/releases/tag/v0.1.0
