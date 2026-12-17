// The timeline bar's data, as a pure function: snapshots in, ticks out.
// It never touches the screen, so it can be unit tested directly.

use std::time::Duration;

use crate::snapshot::{ChangeKind, Snapshot};
use crate::turns::is_gap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    // `Some(kind)` = a snapshot (or a bucket of them); `None` = a time gap.
    pub kind: Option<ChangeKind>,
    pub is_playhead: bool,
    // Is (part of) this tick inside the turn the playhead is in?
    pub in_turn: bool,
    // Found when a saved session was reopened (drawn dim).
    pub offline: bool,
    // Made by `r` (restore), rather than an ordinary edit (drawn in its own colour).
    pub restored: bool,
}

// One tick per snapshot if it fits in `width` columns; otherwise snapshots
// are grouped into buckets (each tick takes the colour of its newest
// snapshot). `playhead` is an index into `snapshots`.
//
// A gap of at least `gap` between snapshots (a new turn) shows as a blank
// column. `turn` is the playhead's turn as (first, last) snapshot indexes;
// its ticks are marked so they can be underlined.
pub fn timeline_ticks(
    snapshots: &[Snapshot],
    playhead: usize,
    width: usize,
    gap: Duration,
    turn: Option<(usize, usize)>,
) -> Vec<Tick> {
    if width == 0 || snapshots.is_empty() {
        return Vec::new();
    }
    // Smallest bucket size that could fit; gaps may need a slightly bigger one.
    // `div_ceil` divides and rounds up (so 10 snapshots in 4 columns = 3 each).
    let mut bucket = snapshots.len().div_ceil(width);
    loop {
        let ticks = build(snapshots, playhead, bucket, gap, turn);
        if ticks.len() <= width || bucket >= snapshots.len() {
            return ticks;
        }
        bucket += 1;
    }
}

fn build(
    snapshots: &[Snapshot],
    playhead: usize,
    bucket: usize,
    gap: Duration,
    turn: Option<(usize, usize)>,
) -> Vec<Tick> {
    let mut ticks = Vec::new();
    let mut prev_last: Option<&Snapshot> = None;
    // `chunks(n)` cuts a slice into pieces of up to n items.
    for (i, chunk) in snapshots.chunks(bucket).enumerate() {
        let (Some(first), Some(last)) = (chunk.first(), chunk.last()) else {
            continue;
        };
        if let Some(prev) = prev_last
            && is_gap(prev, first, gap)
        {
            ticks.push(Tick {
                kind: None,
                is_playhead: false,
                in_turn: false,
                offline: false,
                restored: false,
            });
        }
        let start = i * bucket;
        let end = start + chunk.len() - 1; // the bucket covers start..=end
        ticks.push(Tick {
            kind: Some(last.kind),
            is_playhead: (start..=end).contains(&playhead),
            // Two ranges overlap when each starts before the other ends.
            in_turn: turn.is_some_and(|(a, b)| start <= b && a <= end),
            offline: last.offline,
            restored: last.restored_from.is_some(),
        });
        prev_last = Some(last);
    }
    ticks
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeDelta};
    use std::path::PathBuf;

    // Fake snapshots: (kind, seconds since the first one).
    fn snaps(spec: &[(ChangeKind, i64)]) -> Vec<Snapshot> {
        let start = Local::now();
        spec.iter()
            .enumerate()
            .map(|(i, (kind, secs))| Snapshot {
                id: i + 1,
                path: PathBuf::from("a.txt"),
                kind: *kind,
                contents: None,
                time: start + TimeDelta::seconds(*secs),
                offline: false,
                restored_from: None,
            })
            .collect()
    }

    use ChangeKind::{Created as C, Deleted as D, Modified as M};

    const GAP: Duration = Duration::from_secs(3);

    #[test]
    fn fewer_snapshots_than_width_one_tick_each() {
        let s = snaps(&[(C, 0), (M, 1), (D, 2)]);
        let t = timeline_ticks(&s, 1, 10, GAP, None);
        let kinds: Vec<_> = t.iter().map(|t| t.kind).collect();
        assert_eq!(kinds, [Some(C), Some(M), Some(D)]);
        let heads: Vec<_> = t.iter().map(|t| t.is_playhead).collect();
        assert_eq!(heads, [false, true, false]);
    }

    #[test]
    fn more_snapshots_than_width_are_bucketed() {
        let s = snaps(&[(C, 0), (M, 0), (M, 1), (M, 1), (M, 1), (D, 1)]);
        let t = timeline_ticks(&s, 4, 3, GAP, None); // 6 snapshots, 3 columns: 2 per tick
        assert_eq!(t.len(), 3);
        // Each tick is coloured by the newest snapshot in its bucket.
        assert_eq!(t[0].kind, Some(M));
        assert_eq!(t[2].kind, Some(D));
        // Playhead index 4 sits in the third bucket (indexes 4 and 5).
        let heads: Vec<_> = t.iter().map(|t| t.is_playhead).collect();
        assert_eq!(heads, [false, false, true]);
    }

    #[test]
    fn gap_of_three_seconds_adds_a_blank_tick() {
        let s = snaps(&[(C, 0), (M, 2), (M, 5), (M, 6)]); // 2s: no gap; 3s: gap
        let kinds: Vec<_> = timeline_ticks(&s, 0, 20, GAP, None)
            .iter()
            .map(|t| t.kind)
            .collect();
        assert_eq!(kinds, [Some(C), Some(M), None, Some(M), Some(M)]);
    }

    #[test]
    fn result_never_exceeds_width_even_with_gaps() {
        let s = snaps(&[(C, 0), (M, 10), (M, 20), (M, 30), (M, 40), (M, 50)]);
        for width in 1..=12 {
            assert!(
                timeline_ticks(&s, 0, width, GAP, None).len() <= width,
                "width {width}"
            );
        }
    }

    #[test]
    fn the_playheads_turn_is_marked() {
        // Three turns: indexes 0-1, 2-3, 4. The playhead is in the middle one.
        let s = snaps(&[(C, 0), (M, 1), (M, 10), (M, 11), (M, 30)]);
        let t = timeline_ticks(&s, 2, 20, GAP, Some((2, 3)));
        let marked: Vec<_> = t.iter().map(|t| t.in_turn).collect();
        // ticks: s0 s1 gap s2 s3 gap s4
        assert_eq!(marked, [false, false, false, true, true, false, false]);
        // With bucketing, a bucket that overlaps the turn is marked.
        let t = timeline_ticks(&s, 2, 3, GAP, Some((2, 3)));
        assert!(t.iter().any(|t| t.in_turn));
        assert!(t.len() <= 3);
    }

    #[test]
    fn a_clock_jump_never_panics() {
        let s = snaps(&[(C, 10), (M, 0), (M, 20), (M, 5)]);
        for width in 0..10 {
            let _ = timeline_ticks(&s, 1, width, GAP, None);
        }
    }

    #[test]
    fn empty_or_zero_width() {
        assert!(timeline_ticks(&[], 0, 10, GAP, None).is_empty());
        assert!(timeline_ticks(&snaps(&[(C, 0)]), 0, 0, GAP, None).is_empty());
    }

    #[test]
    fn offline_snapshots_are_marked_and_get_a_gap_before_them() {
        let mut snaps = snaps(&[
            (ChangeKind::Modified, 0),
            (ChangeKind::Modified, 1),
            (ChangeKind::Created, 1),
        ]);
        snaps[2].offline = true;
        let ticks = timeline_ticks(&snaps, 2, 20, Duration::from_secs(3), None);
        let shape: Vec<(bool, bool)> = ticks
            .iter()
            .map(|t| (t.kind.is_some(), t.offline))
            .collect();
        // two live ticks, a blank gap, then the offline one.
        assert_eq!(
            shape,
            [(true, false), (true, false), (false, false), (true, true)]
        );
    }

    #[test]
    fn a_restored_snapshot_is_marked() {
        let mut snaps = snaps(&[(C, 0), (M, 1)]);
        snaps[1].restored_from = Some(1);
        let ticks = timeline_ticks(&snaps, 1, 20, GAP, None);
        let marked: Vec<_> = ticks.iter().map(|t| t.restored).collect();
        assert_eq!(marked, [false, true]);
    }
}
