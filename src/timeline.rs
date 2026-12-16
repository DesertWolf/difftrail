// The timeline bar's data, as a pure function: snapshots in, ticks out.
// It never touches the screen, so it can be unit tested directly.

use crate::snapshot::{ChangeKind, Snapshot};

// A gap of at least this long between snapshots shows as a blank column.
const GAP_MS: i64 = 3000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    // `Some(kind)` = a snapshot (or a bucket of them); `None` = a time gap.
    pub kind: Option<ChangeKind>,
    pub is_playhead: bool,
}

// One tick per snapshot if it fits in `width` columns; otherwise snapshots
// are grouped into buckets (each tick takes the colour of its newest
// snapshot). `playhead` is an index into `snapshots`.
pub fn timeline_ticks(snapshots: &[Snapshot], playhead: usize, width: usize) -> Vec<Tick> {
    if width == 0 || snapshots.is_empty() {
        return Vec::new();
    }
    // Smallest bucket size that could fit; gaps may need a slightly bigger one.
    // `div_ceil` divides and rounds up (so 10 snapshots in 4 columns = 3 each).
    let mut bucket = snapshots.len().div_ceil(width);
    loop {
        let ticks = build(snapshots, playhead, bucket);
        if ticks.len() <= width || bucket >= snapshots.len() {
            return ticks;
        }
        bucket += 1;
    }
}

fn build(snapshots: &[Snapshot], playhead: usize, bucket: usize) -> Vec<Tick> {
    let mut ticks = Vec::new();
    let mut prev_last: Option<&Snapshot> = None;
    // `chunks(n)` cuts a slice into pieces of up to n items.
    for (i, chunk) in snapshots.chunks(bucket).enumerate() {
        let (Some(first), Some(last)) = (chunk.first(), chunk.last()) else {
            continue;
        };
        if let Some(prev) = prev_last
            && (first.time - prev.time).num_milliseconds() >= GAP_MS
        {
            ticks.push(Tick {
                kind: None,
                is_playhead: false,
            });
        }
        let start = i * bucket;
        ticks.push(Tick {
            kind: Some(last.kind),
            is_playhead: (start..start + chunk.len()).contains(&playhead),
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
            })
            .collect()
    }

    use ChangeKind::{Created as C, Deleted as D, Modified as M};

    #[test]
    fn fewer_snapshots_than_width_one_tick_each() {
        let s = snaps(&[(C, 0), (M, 1), (D, 2)]);
        let t = timeline_ticks(&s, 1, 10);
        let kinds: Vec<_> = t.iter().map(|t| t.kind).collect();
        assert_eq!(kinds, [Some(C), Some(M), Some(D)]);
        let heads: Vec<_> = t.iter().map(|t| t.is_playhead).collect();
        assert_eq!(heads, [false, true, false]);
    }

    #[test]
    fn more_snapshots_than_width_are_bucketed() {
        let s = snaps(&[(C, 0), (M, 0), (M, 1), (M, 1), (M, 1), (D, 1)]);
        let t = timeline_ticks(&s, 4, 3); // 6 snapshots, 3 columns: 2 per tick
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
        let kinds: Vec<_> = timeline_ticks(&s, 0, 20).iter().map(|t| t.kind).collect();
        assert_eq!(kinds, [Some(C), Some(M), None, Some(M), Some(M)]);
    }

    #[test]
    fn result_never_exceeds_width_even_with_gaps() {
        let s = snaps(&[(C, 0), (M, 10), (M, 20), (M, 30), (M, 40), (M, 50)]);
        for width in 1..=12 {
            assert!(timeline_ticks(&s, 0, width).len() <= width, "width {width}");
        }
    }

    #[test]
    fn empty_or_zero_width() {
        assert!(timeline_ticks(&[], 0, 10).is_empty());
        assert!(timeline_ticks(&snaps(&[(C, 0)]), 0, 0).is_empty());
    }
}
