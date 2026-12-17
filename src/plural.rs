// "1 file", "2 files": one tiny helper so every count in the program is
// worded the same way. Only regular nouns (add an "s") are supported, which
// is all difftrail needs: file, snapshot, turn, session.

pub fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::count;

    #[test]
    fn one_is_singular_everything_else_is_plural() {
        assert_eq!(count(0, "file"), "0 files");
        assert_eq!(count(1, "file"), "1 file");
        assert_eq!(count(2, "snapshot"), "2 snapshots");
        assert_eq!(count(1, "snapshot"), "1 snapshot");
    }
}
