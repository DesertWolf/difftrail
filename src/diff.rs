// Turns two versions of a text file into a list of changed lines.

// `ChangeTag` is an enum from the `similar` crate: Equal, Delete or Insert.
use similar::{ChangeTag, TextDiff};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    // Line numbers (starting at 1). A removed line has no number in the new
    // file and an added line has none in the old file, hence `Option`.
    pub old_no: Option<usize>,
    pub new_no: Option<usize>,
    pub text: String,
}

#[derive(Debug, Default)]
pub struct FileDiff {
    // A hunk is a group of nearby changes plus a few lines of context.
    // `Vec<Vec<DiffLine>>` is a list of hunks, each a list of lines.
    pub hunks: Vec<Vec<DiffLine>>,
    pub added: usize,
    pub removed: usize,
}

// `&str` arguments are borrowed text: we only look at it, we don't take it.
pub fn diff_text(old: &str, new: &str) -> FileDiff {
    let diff = TextDiff::from_lines(old, new);
    let mut result = FileDiff::default();

    // `grouped_ops(3)` gives groups of operations with 3 lines of context.
    for group in diff.grouped_ops(3) {
        let mut hunk = Vec::new();
        for op in &group {
            // `iter_changes` yields every line of this operation.
            for change in diff.iter_changes(op) {
                // `match` on the change tag, just like on any enum.
                let kind = match change.tag() {
                    ChangeTag::Equal => LineKind::Context,
                    ChangeTag::Insert => {
                        result.added += 1;
                        LineKind::Added
                    }
                    ChangeTag::Delete => {
                        result.removed += 1;
                        LineKind::Removed
                    }
                };
                hunk.push(DiffLine {
                    kind,
                    // similar counts from 0; humans count from 1.
                    // `map(|i| i + 1)` runs the closure on the value inside Some.
                    old_no: change.old_index().map(|i| i + 1),
                    new_no: change.new_index().map(|i| i + 1),
                    text: change.value().trim_end_matches(['\n', '\r']).to_string(),
                });
            }
        }
        result.hunks.push(hunk);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_only() {
        let d = diff_text("", "a\nb\n");
        assert_eq!((d.added, d.removed), (2, 0));
        assert_eq!(d.hunks.len(), 1);
        assert!(d.hunks[0].iter().all(|l| l.kind == LineKind::Added));
        assert_eq!(d.hunks[0][0].new_no, Some(1));
        assert_eq!(d.hunks[0][0].old_no, None);
    }

    #[test]
    fn removed_only() {
        let d = diff_text("a\nb\n", "");
        assert_eq!((d.added, d.removed), (0, 2));
        assert!(d.hunks[0].iter().all(|l| l.kind == LineKind::Removed));
    }

    #[test]
    fn one_changed_line_has_context() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let new = "1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n";
        let d = diff_text(old, new);
        assert_eq!((d.added, d.removed), (1, 1));
        assert_eq!(d.hunks.len(), 1);
        let texts: Vec<&str> = d.hunks[0].iter().map(|l| l.text.as_str()).collect();
        // 3 lines before, the change, 3 lines after.
        assert_eq!(texts, ["2", "3", "4", "5", "FIVE", "6", "7", "8"]);
        assert_eq!(d.hunks[0][0].kind, LineKind::Context);
    }

    #[test]
    fn identical_has_no_hunks() {
        let d = diff_text("a\nb\n", "a\nb\n");
        assert!(d.hunks.is_empty());
        assert_eq!((d.added, d.removed), (0, 0));
    }
}
