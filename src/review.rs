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

// One line of marks.jsonl: a mark was added (`reviewed: true`) or taken away.
// `#[serde(flatten)]` writes the Mark's fields straight into this object, so a
// line reads `{"path":"a.rs","hash":"…","reviewed":true,"time":"…"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkEvent {
    #[serde(flatten)]
    pub mark: Mark,
    pub reviewed: bool,
    pub time: String, // RFC 3339, like snapshot times
}

impl MarkEvent {
    pub fn now(mark: Mark, reviewed: bool) -> MarkEvent {
        MarkEvent {
            mark,
            reviewed,
            time: chrono::Local::now().to_rfc3339(),
        }
    }
}

// Every mark of the session. `Default` gives an empty set.
#[derive(Debug, Clone, Default)]
pub struct Reviews {
    marks: HashSet<Mark>,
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
        if event.reviewed {
            self.marks.insert(event.mark.clone());
        } else {
            self.marks.remove(&event.mark);
        }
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
    fn events_survive_a_round_trip_through_json() {
        let event = MarkEvent::now(Mark::of(p("dir/a.rs"), Some("x")), true);
        let line = serde_json::to_string(&event).unwrap();
        assert!(line.contains("\"path\":\"dir/a.rs\""), "{line}");
        let back: MarkEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(back, event);
    }
}
