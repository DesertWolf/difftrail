// Turns: a burst of edits followed by a quiet gap, roughly one AI step.
// A new turn starts when at least `gap` has passed since the previous snapshot.
//
// Everything here is a pure function of the snapshot list, so it is cheap to
// recompute whenever snapshots change (no caching needed yet) and easy to test.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::diff::diff_text;
use crate::risk::{self, Risk};
use crate::snapshot::{History, Snapshot};

// A turn is a range of snapshot indexes, inclusive at both ends. It is a tiny
// struct (three numbers), so we hand it out by value (`Copy`): cheaper and
// simpler than passing references around. The big things (snapshots, file
// contents) stay where they are and are only borrowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    pub index: usize, // 0 for the first turn
    pub first: usize, // index of its first snapshot
    pub last: usize,  // index of its last snapshot
}

pub const DEFAULT_GAP: Duration = Duration::from_secs(3);

// Does a new turn start at `next`, given the snapshot before it?
//
// Time math: subtracting two chrono times gives a `TimeDelta`, which can be
// negative (if the clock jumped backwards). `std::time::Duration` can't be
// negative, so `to_std()` returns an `Err` for those. We treat that as "no
// gap" instead of panicking: a clock jump never starts a turn.
pub fn is_gap(prev: &Snapshot, next: &Snapshot, gap: Duration) -> bool {
    // Changes found when a saved session was reopened are never part of the
    // turn before them, however soon after it difftrail was started again.
    if next.offline && !prev.offline {
        return true;
    }
    (next.time - prev.time)
        .to_std()
        .map(|elapsed| elapsed >= gap)
        .unwrap_or(false)
}

pub fn group_turns(snapshots: &[Snapshot], gap: Duration) -> Vec<Turn> {
    if snapshots.is_empty() {
        return Vec::new();
    }
    let mut turns = Vec::new();
    let mut first = 0;
    // `windows(2)` slides a 2-wide window along the slice: (0,1), (1,2), ...
    // It is how you compare each item with its neighbour. `enumerate` counts
    // the windows, so window `i` holds snapshots `i` and `i + 1`.
    for (i, pair) in snapshots.windows(2).enumerate() {
        // Matching on a slice pattern: "if this slice is exactly two items".
        if let [prev, next] = pair
            && is_gap(prev, next, gap)
        {
            turns.push(Turn {
                index: turns.len(),
                first,
                last: i, // the snapshot before the gap closes this turn
            });
            first = i + 1;
        }
    }
    turns.push(Turn {
        index: turns.len(),
        first,
        last: snapshots.len() - 1,
    });
    turns
}

// The turn that contains snapshot `snapshot_index`. Returns a reference into
// the slice (no copy); `Option` because the index may be out of range.
pub fn turn_of(turns: &[Turn], snapshot_index: usize) -> Option<&Turn> {
    turns
        .iter()
        .find(|t| t.first <= snapshot_index && snapshot_index <= t.last)
}

// One file's changes within a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTotals {
    pub path: PathBuf,
    pub added: usize,
    pub removed: usize,
    // Session mode only: listed because it was already different from the
    // baseline at launch, with no snapshot of its own. Always false for turns.
    pub pre_existing: bool,
    // Why this change deserves a closer look (empty if nothing stands out).
    pub risks: Vec<Risk>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TurnSummary {
    pub files: Vec<FileTotals>, // most recently touched first
    pub added: usize,
    pub removed: usize,
}

// The files touched by the snapshots of `turn` up to and including
// `upto_index`, most recently touched first. (`upto_index` lets the playhead
// sit in the middle of a turn: "the turn so far".)
pub fn files_touched<'a>(history: &'a History, turn: &Turn, upto_index: usize) -> Vec<&'a Path> {
    let end = upto_index.clamp(turn.first, turn.last);
    // `&history.snapshots[turn.first..=end]` is a slice: a borrowed window
    // onto part of the Vec. `..=` includes the end.
    let in_turn = history.snapshots.get(turn.first..=end).unwrap_or_default();
    let mut seen: HashSet<&Path> = HashSet::new();
    let mut out = Vec::new();
    for snap in in_turn.iter().rev() {
        if seen.insert(snap.path.as_path()) {
            out.push(snap.path.as_path());
        }
    }
    out
}

// Per-file and total +/- for the turn so far: each file as it was just before
// the turn started, against its contents as of `upto_index`.
pub fn summarize(history: &History, turn: &Turn, upto_index: usize) -> TurnSummary {
    let end = upto_index.clamp(turn.first, turn.last);
    let mut summary = TurnSummary::default();
    for path in files_touched(history, turn, end) {
        // Snapshot ids are index + 1. "As of id N" means snapshots 1..=N, so
        // `turn.first` (an index) is also the id of the snapshot just before
        // the turn, and `end + 1` is the id of snapshot `end`.
        let before = history.contents_at(path, turn.first);
        let after = history.contents_at(path, end + 1);
        let d = diff_text(before.unwrap_or(""), after.unwrap_or(""));
        let deleted = before.is_some() && after.is_none();
        summary.added += d.added;
        summary.removed += d.removed;
        summary.files.push(FileTotals {
            path: path.to_path_buf(),
            added: d.added,
            removed: d.removed,
            pre_existing: false,
            risks: risk::assess(path, &d, deleted),
        });
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::ChangeKind;
    use chrono::{Local, TimeDelta};

    // Fake snapshots at the given offsets (in milliseconds) from a start time.
    fn snaps_at(offsets_ms: &[i64]) -> Vec<Snapshot> {
        let start = Local::now();
        offsets_ms
            .iter()
            .enumerate()
            .map(|(i, ms)| Snapshot {
                id: i + 1,
                path: PathBuf::from("a.txt"),
                kind: ChangeKind::Modified,
                contents: Some(String::new()),
                time: start + TimeDelta::milliseconds(*ms),
                offline: false,
                restored_from: None,
            })
            .collect()
    }

    fn ranges(turns: &[Turn]) -> Vec<(usize, usize)> {
        turns.iter().map(|t| (t.first, t.last)).collect()
    }

    const GAP: Duration = Duration::from_secs(3);

    #[test]
    fn no_snapshots_no_turns() {
        assert!(group_turns(&[], GAP).is_empty());
    }

    #[test]
    fn a_single_snapshot_is_one_turn() {
        let t = group_turns(&snaps_at(&[0]), GAP);
        assert_eq!(
            t,
            [Turn {
                index: 0,
                first: 0,
                last: 0
            }]
        );
    }

    #[test]
    fn one_burst_is_one_turn() {
        let t = group_turns(&snaps_at(&[0, 500, 1_000, 2_500, 4_000]), GAP);
        assert_eq!(ranges(&t), [(0, 4)]); // every step is under 3 s
    }

    #[test]
    fn several_bursts() {
        let t = group_turns(
            &snaps_at(&[0, 100, 200, 10_000, 10_100, 30_000, 60_000, 60_001]),
            GAP,
        );
        assert_eq!(ranges(&t), [(0, 2), (3, 4), (5, 5), (6, 7)]);
        let indexes: Vec<_> = t.iter().map(|t| t.index).collect();
        assert_eq!(indexes, [0, 1, 2, 3]);
        // Every snapshot belongs to exactly one turn.
        for i in 0..8 {
            assert!(turn_of(&t, i).is_some(), "{i}");
        }
        assert_eq!(turn_of(&t, 4).unwrap().index, 1);
        assert!(turn_of(&t, 8).is_none());
    }

    #[test]
    fn a_gap_exactly_equal_to_the_threshold_starts_a_new_turn() {
        let t = group_turns(&snaps_at(&[0, 3_000]), GAP);
        assert_eq!(ranges(&t), [(0, 0), (1, 1)]);
        // One millisecond less stays in the same turn.
        let t = group_turns(&snaps_at(&[0, 2_999]), GAP);
        assert_eq!(ranges(&t), [(0, 1)]);
    }

    #[test]
    fn a_clock_that_jumps_backwards_never_panics_or_splits() {
        // Time goes 0, 5 s, then back to 1 s, then 2 s: the backwards step
        // (negative gap) is not a gap.
        let t = group_turns(&snaps_at(&[0, 5_000, 1_000, 2_000]), GAP);
        assert_eq!(ranges(&t), [(0, 0), (1, 3)]);
        // Wildly unsorted input is fine too, and still covers everything.
        let t = group_turns(&snaps_at(&[9_000, 0, 20_000, 1, 0, 40_000]), GAP);
        assert_eq!(t.first().unwrap().first, 0);
        assert_eq!(t.last().unwrap().last, 5);
        let total: usize = t.iter().map(|t| t.last - t.first + 1).sum();
        assert_eq!(total, 6);
    }

    #[test]
    fn zero_gap_makes_every_snapshot_its_own_turn() {
        let t = group_turns(&snaps_at(&[0, 0, 0]), Duration::ZERO);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn summaries_compare_with_the_start_of_the_turn() {
        let mut h = History::new();
        h.set_start("a.rs".into(), "1\n2\n3\n".into());
        h.finish_baseline(crate::snapshot::BaselineSource::Start);
        h.record(Path::new("a.rs"), Some("1\nTWO\n3\n".into())); // idx 0: turn 0
        h.record(Path::new("b.rs"), Some("new\n".into())); // idx 1: turn 1
        h.record(Path::new("a.rs"), Some("1\nTWO\n3\n4\n".into())); // idx 2: turn 1
        h.record(Path::new("a.rs"), Some("ONE\nTWO\n3\n4\n".into())); // idx 3: turn 1
        let turn = Turn {
            index: 1,
            first: 1,
            last: 3,
        };

        // Whole turn: a.rs went from "1 TWO 3" to "ONE TWO 3 4": +2 -1.
        let s = summarize(&h, &turn, 3);
        let files: Vec<_> = s
            .files
            .iter()
            .map(|f| (f.path.to_str().unwrap(), f.added, f.removed))
            .collect();
        assert_eq!(files, [("a.rs", 2, 1), ("b.rs", 1, 0)]);
        assert_eq!((s.added, s.removed), (3, 1));

        // Turn so far, at idx 2: a.rs only gained "4" so far.
        let s = summarize(&h, &turn, 2);
        let files: Vec<_> = s
            .files
            .iter()
            .map(|f| (f.path.to_str().unwrap(), f.added, f.removed))
            .collect();
        assert_eq!(files, [("a.rs", 1, 0), ("b.rs", 1, 0)]);

        // At idx 1: only b.rs has been touched yet.
        let s = summarize(&h, &turn, 1);
        assert_eq!(s.files.len(), 1);
        assert_eq!(files_touched(&h, &turn, 1), [Path::new("b.rs")]);

        // The first turn compares with the baseline.
        let first = Turn {
            index: 0,
            first: 0,
            last: 0,
        };
        let s = summarize(&h, &first, 0);
        assert_eq!((s.added, s.removed), (1, 1));
        // An index past the end of the turn is clamped, not a panic.
        assert_eq!(summarize(&h, &turn, 99), summarize(&h, &turn, 3));
    }

    #[test]
    fn offline_changes_never_join_the_turn_before_them() {
        let mut snaps = snaps_at(&[0, 100, 200, 300]);
        // Found 100 ms after the last live snapshot: well inside the gap.
        snaps[2].offline = true;
        snaps[3].offline = true;
        let turns = group_turns(&snaps, Duration::from_secs(3));
        let ranges: Vec<(usize, usize)> = turns.iter().map(|t| (t.first, t.last)).collect();
        assert_eq!(ranges, [(0, 1), (2, 3)]);
    }
}
