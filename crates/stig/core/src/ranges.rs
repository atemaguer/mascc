//! Pure line-range arithmetic (used by mascc-stig-git and mascc-stig-lang). All ranges are 1-based and inclusive.
//!
//! Character indexes are byte offsets into the `&str`; only line numbers leave this module.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// (start, end), 1-based, inclusive. The empty range (p, p-1) means "before line p".
pub type Range = (i64, i64);

/// Number of lines in text ("a\nb" and "a\nb\n" both have 2; "" has 0).
pub fn count_lines(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    let n = text.bytes().filter(|b| *b == b'\n').count() as i64;
    if text.ends_with('\n') {
        n
    } else {
        n + 1
    }
}

/// 1-based line containing the byte at `idx`.
pub fn line_at(text: &str, idx: usize) -> i64 {
    1 + text.as_bytes().iter().take(idx).filter(|b| **b == b'\n').count() as i64
}

/// How many lines a snippet spans once inserted (a trailing newline doesn't start a new line).
pub fn span_lines(snippet: &str) -> i64 {
    count_lines(snippet).max(1)
}

/// Non-overlapping occurrence byte offsets of `needle`, left to right.
pub fn find_all(haystack: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    haystack.match_indices(needle).map(|(i, _)| i).collect()
}

/// A replaced line range: what an edit changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRange {
    /// Replaced lines in the pre-image. A pure insertion replaces nothing: it is the empty range (p, p-1), meaning
    /// "inserted before line p" (git's convention), so it overlaps only ranges that span p-1..p.
    pub old: Range,
    /// Inserted lines in the post-image; None when the replacement is empty (pure deletion).
    pub new: Option<Range>,
}

/// Ranges touched by an Edit (old_string → new_string) applied to `pre`. Only the first occurrence unless
/// `replace_all`. Empty if old_string isn't found.
pub fn edit_ranges(pre: &str, old_str: &str, new_str: &str, replace_all: bool) -> Vec<EditRange> {
    let idxs = find_all(pre, old_str);
    let used: &[usize] = if replace_all { &idxs } else { &idxs[..idxs.len().min(1)] };
    let old_span = span_lines(old_str);
    let new_span = if new_str.is_empty() { 0 } else { span_lines(new_str) };
    let delta = new_span - old_span;
    used.iter()
        .enumerate()
        .map(|(i, &idx)| {
            let start = line_at(pre, idx);
            let new_start = start + i as i64 * delta;
            EditRange {
                old: (start, start + old_span - 1),
                new: if new_span == 0 { None } else { Some((new_start, new_start + new_span - 1)) },
            }
        })
        .collect()
}

fn finite_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite())
}

/// Lines returned by a Read with Claude Code's offset/limit semantics (offset = first line, 1-based). `offset` and
/// `limit` are the tool input's values, whatever their JSON type (only numbers count; `Value::Null` for a missing one).
pub fn read_range(total_lines: i64, offset: &Value, limit: &Value) -> Option<Range> {
    if total_lines <= 0 {
        return None;
    }
    let start = (finite_number(offset).map(f64::floor).unwrap_or(1.0) as i64).max(1);
    let lim = finite_number(limit).filter(|l| *l > 0.0).map(|l| l.floor() as i64).unwrap_or(2000);
    if start > total_lines {
        return None;
    }
    Some((start, total_lines.min(start + lim - 1)))
}

/// Ranges from a unified-diff style structured patch (`[{oldStart, oldLines, newStart, newLines, lines?}]`). When hunk
/// `lines` (' '/'-'/'+' prefixed) are present, context lines are excluded and each contiguous block of changes becomes
/// its own range (one hunk can hold several changes separated by unchanged lines — Claude Code's Edit responses do
/// this). Otherwise the whole hunk is used. None if malformed (`Value::Null` included).
pub fn patch_ranges(patch: &Value) -> Option<Vec<EditRange>> {
    let arr = patch.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for h in arr {
        let o = h.as_object()?;
        let num = |k: &str| o.get(k).and_then(Value::as_f64);
        let (os, ol, ns, nl) = (num("oldStart")?, num("oldLines")?, num("newStart")?, num("newLines")?);
        let (os, ol, ns, nl) = (os as i64, ol as i64, ns as i64, nl as i64);
        let lines: Option<Vec<&str>> = o.get("lines").and_then(Value::as_array).and_then(|a| a.iter().map(Value::as_str).collect());
        let blocks = lines.map(|l| change_blocks(os, ns, &l)).unwrap_or_default();
        if !blocks.is_empty() {
            out.extend(blocks);
        } else {
            out.push(EditRange { old: (os, os + ol.max(1) - 1), new: if nl > 0 { Some((ns, ns + nl - 1)) } else { None } });
        }
    }
    Some(out)
}

fn change_blocks(old_start: i64, new_start: i64, lines: &[&str]) -> Vec<EditRange> {
    struct Block {
        anchor: i64,
        old: Option<Range>,
        new: Option<Range>,
    }
    let mut out = Vec::new();
    let (mut o, mut n) = (old_start, new_start);
    let mut block: Option<Block> = None;
    let flush = |block: &mut Option<Block>, out: &mut Vec<EditRange>| {
        if let Some(b) = block.take() {
            // Pure insertion: the empty range before the line the insertion precedes.
            out.push(EditRange { old: b.old.unwrap_or((b.anchor, b.anchor - 1)), new: b.new });
        }
    };
    for l in lines {
        match l.chars().next() {
            Some('-') => {
                let b = block.get_or_insert(Block { anchor: o, old: None, new: None });
                b.old = Some(b.old.map_or((o, o), |r| (r.0, o)));
                o += 1;
            }
            Some('+') => {
                let b = block.get_or_insert(Block { anchor: o, old: None, new: None });
                b.new = Some(b.new.map_or((n, n), |r| (r.0, n)));
                n += 1;
            }
            Some('\\') => {} // "\ No newline at end of file"
            _ => {
                flush(&mut block, &mut out);
                o += 1;
                n += 1;
            }
        }
    }
    flush(&mut block, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn er(old: Range, new: Option<Range>) -> EditRange {
        EditRange { old, new }
    }

    #[test]
    fn count_lines_cases() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("a\nb\n"), 2);
        assert_eq!(count_lines("\n\n"), 2);
    }

    #[test]
    fn line_at_cases() {
        let t = "ab\ncd\nef";
        assert_eq!(line_at(t, 0), 1);
        assert_eq!(line_at(t, 2), 1); // the newline itself belongs to line 1
        assert_eq!(line_at(t, 3), 2);
        assert_eq!(line_at(t, 7), 3);
    }

    #[test]
    fn edit_ranges_single_line_replacement() {
        assert_eq!(edit_ranges("l1\nl2\nl3\n", "l2", "L2", false), vec![er((2, 2), Some((2, 2)))]);
    }

    #[test]
    fn edit_ranges_grow_shrink_trailing_newline_deletion() {
        let pre = "a\nb\nc\nd\n";
        assert_eq!(edit_ranges(pre, "b\nc", "x\ny\nz", false), vec![er((2, 3), Some((2, 4)))]);
        assert_eq!(edit_ranges(pre, "b\nc\n", "q\n", false), vec![er((2, 3), Some((2, 2)))]);
        assert_eq!(edit_ranges(pre, "c\n", "", false), vec![er((3, 3), None)]);
    }

    #[test]
    fn edit_ranges_replace_all_shifts_later_occurrences() {
        let pre = "x\nk\nx\nk\n";
        // each "x" becomes 2 lines, so the second occurrence moves down by one
        assert_eq!(edit_ranges(pre, "x", "y\ny", true), vec![er((1, 1), Some((1, 2))), er((3, 3), Some((4, 5)))]);
        assert_eq!(edit_ranges(pre, "x", "y", false).len(), 1);
        assert_eq!(edit_ranges(pre, "nope", "y", true), vec![]);
    }

    #[test]
    fn read_range_follows_offset_limit_and_clamps() {
        let n = Value::Null;
        assert_eq!(read_range(10, &n, &n), Some((1, 10)));
        assert_eq!(read_range(10, &json!(3), &json!(4)), Some((3, 6)));
        assert_eq!(read_range(10, &json!(8), &json!(100)), Some((8, 10)));
        assert_eq!(read_range(10, &json!(11), &n), None);
        assert_eq!(read_range(0, &n, &n), None);
        assert_eq!(read_range(5000, &n, &n), Some((1, 2000)));
        assert_eq!(read_range(10, &json!("3"), &json!(-1)), Some((1, 10)));
        assert_eq!(read_range(10, &json!(2.7), &json!(2.5)), Some((2, 3)));
        assert_eq!(read_range(10, &json!(-4), &n), Some((1, 10)), "offsets below 1 start at line 1");
    }

    #[test]
    fn patch_ranges_excludes_context_lines_when_hunk_lines_are_present() {
        let hunk = json!({"oldStart": 1, "oldLines": 5, "newStart": 1, "newLines": 6, "lines": [" a", " b", "-c", "+C1", "+C2", " d", " e"]});
        assert_eq!(patch_ranges(&json!([hunk])), Some(vec![er((3, 3), Some((3, 4)))]));
        // a pure insertion is the empty range before the line it precedes
        let ins = json!({"oldStart": 1, "oldLines": 2, "newStart": 1, "newLines": 3, "lines": [" a", "+new", " b"]});
        assert_eq!(patch_ranges(&json!([ins])), Some(vec![er((2, 1), Some((2, 2)))]));
        // one hunk with two changes separated by context (shape observed from Claude Code's Edit)
        let two = json!({
            "oldStart": 1, "oldLines": 5, "newStart": 1, "newLines": 5,
            "lines": ["-from app import foo", "+from app import double", " ", " ", " def triple_foo(x):", "-    return foo(x) * 3", "+    return double(x) * 3"],
        });
        assert_eq!(patch_ranges(&json!([two])), Some(vec![er((1, 1), Some((1, 1))), er((5, 5), Some((5, 5)))]));
        // without lines: whole hunk
        assert_eq!(
            patch_ranges(&json!([{"oldStart": 4, "oldLines": 2, "newStart": 4, "newLines": 3}])),
            Some(vec![er((4, 5), Some((4, 6)))])
        );
        assert_eq!(patch_ranges(&json!([{"oldStart": "x"}])), None);
        assert_eq!(patch_ranges(&Value::Null), None);
        // a hunk of a new file (oldStart 0): the insertion is the empty range before line 0, negative end included
        let add = json!({"oldStart": 0, "oldLines": 0, "newStart": 1, "newLines": 2, "lines": ["+a", "+b"]});
        assert_eq!(patch_ranges(&json!([add])), Some(vec![er((0, -1), Some((1, 2)))]));
        // one non-string line: the whole hunk
        let mixed = json!({"oldStart": 2, "oldLines": 1, "newStart": 2, "newLines": 1, "lines": ["-a", 1]});
        assert_eq!(patch_ranges(&json!([mixed])), Some(vec![er((2, 2), Some((2, 2)))]));
        assert_eq!(patch_ranges(&json!([])), None);
    }
}
