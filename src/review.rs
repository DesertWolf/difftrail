// Review marks: which files you have looked at and are happy with.
//
// A mark belongs to the exact CONTENTS you reviewed, not just to the file
// name. We remember the pair (path, hash of the contents). If the AI edits the
// file again, its contents change, so the hash changes, and the file shows as
// not reviewed again all by itself: a new change can't hide behind an old ✓.
// (Hashes are explained at the top of store.rs.)
//
// Because old versions keep their marks too, scrolling back in time still
// shows what you had reviewed back then.
//
// The same idea is used to DISMISS risk flags (`d`): "I've seen why this
// version was flagged, it's fine." A new edit brings the flags back.
//
// Marks are saved next to the session's snapshots, in `marks.jsonl`: one line
// per mark added or taken away. Loading replays the lines in order.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::store::hash_text;

// One reviewed version of one file. `hash` is None for a deleted file (there
// are no contents to hash, but "I saw that it was deleted" is still a review).
//
// `derive(Hash, Eq)` lets a Mark be stored in a HashSet.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Mark {
    pub path: PathBuf,
    pub hash: Option<String>,
}

impl Mark {
    // The mark for `path` with these contents (None = the file is deleted).
    pub fn of(path: &Path, contents: Option<&str>) -> Mark {
        Mark {
            path: path.to_path_buf(),
            hash: contents.map(hash_text),
        }
    }
}

// What a mark says about the file version.
// `rename_all = "snake_case"` writes `Reviewed` as "reviewed" in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkKind {
    #[default]
    Reviewed,
    FlagsDismissed,
}

// One line of marks.jsonl: a mark was added (`reviewed: true`) or taken away.
// `#[serde(flatten)]` writes the Mark's fields straight into this object, so a
// line reads `{"path":"a.rs","hash":"…","reviewed":true,"time":"…"}`.
// (`reviewed` is really "is this mark on?"; the name stayed from v0.2.0.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkEvent {
    #[serde(flatten)]
    pub mark: Mark,
    pub reviewed: bool,
    pub time: String, // RFC 3339, like snapshot times
    // Lines written by v0.2.0 have no `kind`: `default` makes them Reviewed.
    #[serde(default)]
    pub kind: MarkKind,
}

impl MarkEvent {
    pub fn now(mark: Mark, reviewed: bool) -> MarkEvent {
        MarkEvent::of_kind(MarkKind::Reviewed, mark, reviewed)
    }

    pub fn of_kind(kind: MarkKind, mark: Mark, on: bool) -> MarkEvent {
        MarkEvent {
            mark,
            reviewed: on,
            time: chrono::Local::now().to_rfc3339(),
            kind,
        }
    }
}

// Every mark of the session. `Default` gives an empty set.
#[derive(Debug, Clone, Default)]
pub struct Reviews {
    marks: HashSet<Mark>,
    dismissed: HashSet<Mark>, // versions whose risk flags were dismissed
}

impl Reviews {
    // Rebuild the marks from saved events, oldest first.
    pub fn from_events(events: &[MarkEvent]) -> Reviews {
        let mut reviews = Reviews::default();
        for event in events {
            reviews.apply(event);
        }
        reviews
    }

    pub fn apply(&mut self, event: &MarkEvent) {
        // Pick the set this event is about, then add to it or remove from it.
        let set = match event.kind {
            MarkKind::Reviewed => &mut self.marks,
            MarkKind::FlagsDismissed => &mut self.dismissed,
        };
        if event.reviewed {
            set.insert(event.mark.clone());
        } else {
            set.remove(&event.mark);
        }
    }

    pub fn is_dismissed(&self, mark: &Mark) -> bool {
        self.dismissed.contains(mark)
    }

    pub fn is_reviewed(&self, mark: &Mark) -> bool {
        self.marks.contains(mark)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> &Path {
        Path::new(s)
    }

    #[test]
    fn a_mark_only_covers_the_contents_that_were_reviewed() {
        let mut reviews = Reviews::default();
        reviews.apply(&MarkEvent::now(Mark::of(p("a.rs"), Some("v1")), true));
        assert!(reviews.is_reviewed(&Mark::of(p("a.rs"), Some("v1"))));
        // The AI changed the file: not reviewed any more.
        assert!(!reviews.is_reviewed(&Mark::of(p("a.rs"), Some("v2"))));
        // Same contents, other file: not reviewed either.
        assert!(!reviews.is_reviewed(&Mark::of(p("b.rs"), Some("v1"))));
    }

    #[test]
    fn deleted_files_can_be_marked() {
        let mut reviews = Reviews::default();
        reviews.apply(&MarkEvent::now(Mark::of(p("gone.rs"), None), true));
        assert!(reviews.is_reviewed(&Mark::of(p("gone.rs"), None)));
        assert!(!reviews.is_reviewed(&Mark::of(p("gone.rs"), Some(""))));
    }

    #[test]
    fn replaying_events_ends_with_the_last_word() {
        let m = Mark::of(p("a.rs"), Some("x"));
        let events = [
            MarkEvent::now(m.clone(), true),
            MarkEvent::now(m.clone(), false),
            MarkEvent::now(m.clone(), true),
        ];
        assert!(Reviews::from_events(&events).is_reviewed(&m));
        assert!(!Reviews::from_events(&events[..2]).is_reviewed(&m));
    }

    #[test]
    fn dismissing_flags_is_separate_from_reviewing() {
        let m = Mark::of(p("Cargo.toml"), Some("x"));
        let mut reviews = Reviews::default();
        reviews.apply(&MarkEvent::of_kind(
            MarkKind::FlagsDismissed,
            m.clone(),
            true,
        ));
        assert!(reviews.is_dismissed(&m));
        assert!(!reviews.is_reviewed(&m));
        assert!(!reviews.is_dismissed(&Mark::of(p("Cargo.toml"), Some("y"))));
    }

    #[test]
    fn lines_from_v0_2_0_without_a_kind_are_review_marks() {
        let line =
            r#"{"path":"a.rs","hash":null,"reviewed":true,"time":"2026-12-17T04:00:00+00:00"}"#;
        let event: MarkEvent = serde_json::from_str(line).unwrap();
        assert_eq!(event.kind, MarkKind::Reviewed);
    }

    #[test]
    fn events_survive_a_round_trip_through_json() {
        let event = MarkEvent::now(Mark::of(p("dir/a.rs"), Some("x")), true);
        let line = serde_json::to_string(&event).unwrap();
        assert!(line.contains("\"path\":\"dir/a.rs\""), "{line}");
        let back: MarkEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(back, event);
    }
}
