//! Changed line ranges between two versions of a file, for writers that don't describe
//! their own edits (Codex apply_patch, shell redirections). Common prefix/suffix are trimmed; the middle is diffed with
//! an LCS table when small enough, otherwise reported as one hunk (an over-approximation, never an under-approximation).

use crate::ranges::EditRange;

const MAX_CELLS: usize = 4_000_000;

/// Lines of a text: "" has none, and a trailing newline doesn't start one.
pub fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// Hunks as [`EditRange`]: `old` lines replaced — a pure insertion is the empty range (p, p-1) ("before line p",
/// git's convention); `new` None for deletions.
pub fn changed_ranges(before: &str, after: &str) -> Vec<EditRange> {
    let a = split_lines(before);
    let b = split_lines(after);
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let am = &a[pre..a.len() - suf];
    let bm = &b[pre..b.len() - suf];
    if am.is_empty() && bm.is_empty() {
        return Vec::new();
    }
    if am.len().saturating_mul(bm.len()) > MAX_CELLS {
        return vec![hunk(pre, am.len(), pre, bm.len())];
    }

    // LCS table over the middle (suffix-major so we can walk forward).
    let (n, m) = (am.len(), bm.len());
    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * w + j] = if am[i] == bm[j] { dp[(i + 1) * w + j + 1] + 1 } else { dp[(i + 1) * w + j].max(dp[i * w + j + 1]) };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    let mut open: Option<(usize, usize)> = None;
    while i < n || j < m {
        if i < n && j < m && am[i] == bm[j] {
            if let Some((ai, bj)) = open.take() {
                out.push(hunk(pre + ai, i - ai, pre + bj, j - bj));
            }
            i += 1;
            j += 1;
        } else {
            open.get_or_insert((i, j));
            if j < m && (i >= n || dp[i * w + j + 1] >= dp[(i + 1) * w + j]) {
                j += 1;
            } else {
                i += 1;
            }
        }
    }
    if let Some((ai, bj)) = open {
        out.push(hunk(pre + ai, i - ai, pre + bj, j - bj));
    }
    out
}

/// 0-based start + count on each side → 1-based EditRange.
fn hunk(a_start: usize, a_count: usize, b_start: usize, b_count: usize) -> EditRange {
    let (a_start, a_count, b_start, b_count) = (a_start as i64, a_count as i64, b_start as i64, b_count as i64);
    let old = if a_count > 0 { (a_start + 1, a_start + a_count) } else { (a_start + 1, a_start) };
    EditRange { old, new: if b_count > 0 { Some((b_start + 1, b_start + b_count)) } else { None } }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn er(old: (i64, i64), new: Option<(i64, i64)>) -> EditRange {
        EditRange { old, new }
    }

    #[test]
    fn single_replacement_growth_deletion_insertion_no_change() {
        let base = "a\nb\nc\nd\ne\n";
        assert_eq!(changed_ranges(base, base), vec![]);
        assert_eq!(changed_ranges(base, "a\nB\nc\nd\ne\n"), vec![er((2, 2), Some((2, 2)))]);
        assert_eq!(changed_ranges(base, "a\nb1\nb2\nb3\nc\nd\ne\n"), vec![er((2, 2), Some((2, 4)))]);
        assert_eq!(changed_ranges(base, "a\nd\ne\n"), vec![er((2, 3), None)]);
        // a pure insertion is the empty range before line 3
        assert_eq!(changed_ranges(base, "a\nb\nNEW\nc\nd\ne\n"), vec![er((3, 2), Some((3, 3)))]);
    }

    #[test]
    fn several_separated_hunks_are_reported_separately() {
        let before = "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n";
        let after = "def foo(a, k):\n    return a\n\n\ndef bar():\n    return foo(1, 2)\n";
        assert_eq!(changed_ranges(before, after), vec![er((1, 1), Some((1, 1))), er((6, 6), Some((6, 6)))]);
    }

    #[test]
    fn new_and_emptied_files() {
        assert_eq!(changed_ranges("", "x\ny\n"), vec![er((1, 0), Some((1, 2)))]);
        assert_eq!(changed_ranges("x\ny\n", ""), vec![er((1, 2), None)]);
    }

    #[test]
    fn a_final_newline_is_not_a_line() {
        assert_eq!(changed_ranges("x", "x\n"), vec![]);
        assert_eq!(changed_ranges("", "x\n"), vec![er((1, 0), Some((1, 1)))]);
        assert_eq!(changed_ranges("a\nc\n", "a\nb\nc\n"), vec![er((2, 1), Some((2, 2)))], "a pure insertion");
    }

    #[test]
    fn a_middle_too_large_for_the_table_is_one_hunk() {
        // 2001 x 2001 changed lines > MAX_CELLS: one hunk over the whole middle, not an LCS walk.
        let a: String = (0..2001).map(|i| format!("a{i}\n")).collect();
        let b: String = (0..2001).map(|i| format!("b{i}\n")).collect();
        let (a, b) = (format!("top\n{a}bottom\n"), format!("top\n{b}bottom\n"));
        assert_eq!(changed_ranges(&a, &b), vec![er((2, 2002), Some((2, 2002)))]);
    }

    #[test]
    fn interleaved_changes_inside_the_middle() {
        assert_eq!(changed_ranges("a\nx\nb\ny\nc\n", "a\nX\nb\nY\nc\n"), vec![er((2, 2), Some((2, 2))), er((4, 4), Some((4, 4)))]);
    }
}
