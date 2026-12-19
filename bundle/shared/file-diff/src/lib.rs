//! Unified diff generation shared by first-party file-editing bundles
//! (`hya/hashline` and `hya/coding-extras`).

use std::path::Path;

use similar::{ChangeTag, TextDiff};

/// Unified diff patch and line-change counts between two versions of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// Unified diff patch string with file headers.
    pub patch: String,
    /// Number of inserted lines.
    pub additions: usize,
    /// Number of deleted lines.
    pub deletions: usize,
}

/// Compute a unified diff and line-change counts for `path` from `content_old`
/// to `content_new`.
#[must_use]
pub fn create(path: &Path, content_old: &str, content_new: &str) -> FileDiff {
    let diff = TextDiff::from_lines(content_old, content_new);
    let mut additions = 0;
    let mut deletions = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Delete => deletions += change_line_count(change.value()),
            ChangeTag::Insert => additions += change_line_count(change.value()),
            ChangeTag::Equal => {}
        }
    }
    let path = path.to_string_lossy().replace('\\', "/");
    FileDiff {
        patch: diff.unified_diff().header(&path, &path).to_string(),
        additions,
        deletions,
    }
}

fn change_line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    text.lines().count().max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_counts_additions_and_deletions() {
        let diff = create(
            Path::new("demo.txt"),
            "alpha\nbeta\ngamma\n",
            "alpha\nBETA\ndelta\ngamma\n",
        );
        assert_eq!(diff.additions, 2);
        assert_eq!(diff.deletions, 1);
        assert!(diff.patch.contains("-beta"));
        assert!(diff.patch.contains("+BETA"));
        assert!(diff.patch.contains("+delta"));
    }
}
