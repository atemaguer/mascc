//! Unified diffs in git's format: `diff --git a/… b/…`, `--- a/…`, `+++ b/…`,
//! `@@ -l,s +l,s @@` hunks, three lines of context, "\ No newline at end of file"; from two texts, for
//! `mascc diff --uncommitted`. The line diff is [`crate::linediff`]'s.

use serde::Serialize;

use crate::linediff::{changed_ranges, split_lines};

/// A change block, 0-based: `a_len` lines at `a_start` of the old text replaced by `b_len` lines at `b_start` of the new.
#[derive(Debug, Clone, Copy)]
struct Block {
    a_start: i64,
    a_len: i64,
    b_start: i64,
    b_len: i64,
}

fn blocks(a: &str, b: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut delta = 0;
    for r in changed_ranges(a, b) {
        let a_start = r.old.0 - 1;
        let a_len = (r.old.1 - r.old.0 + 1).max(0);
        let b_len = r.new.map_or(0, |n| n.1 - n.0 + 1);
        let b_start = r.new.map_or(a_start + delta, |n| n.0 - 1);
        out.push(Block { a_start, a_len, b_start, b_len });
        delta += b_len - a_len;
    }
    out
}

/// One `@@` hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    /// 1-based starts and lengths, as in the `@@` header.
    pub old_start: i64,
    pub old_lines: i64,
    pub new_start: i64,
    pub new_lines: i64,
    /// ' ', '-' or '+' followed by the line; "\ No newline at end of file" after a last line without one.
    pub lines: Vec<String>,
}

/// Options for [`hunks`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HunkOptions {
    /// Lines of context around each change (default 3, as git). `usize::MAX`: one hunk with the whole texts.
    pub context: Option<usize>,
    /// Line numbers of the first line of each text (when the texts are excerpts of files, e.g. one function).
    pub old_first_line: Option<i64>,
    pub new_first_line: Option<i64>,
}

const NO_EOL: &str = "\\ No newline at end of file";

/// The hunks of the diff from `a` to `b`.
pub fn hunks(a: &str, b: &str, o: &HunkOptions) -> Vec<Hunk> {
    let al = split_lines(a);
    let bl = split_lines(b);
    // "Infinity" stays far from overflow when doubled and added.
    let c = o.context.unwrap_or(3).min(i64::MAX as usize / 4) as i64;
    let ao = o.old_first_line.unwrap_or(1) - 1;
    let bo = o.new_first_line.unwrap_or(1) - 1;
    let bs = blocks(a, b);
    if bs.is_empty() {
        return Vec::new();
    }
    // Group blocks whose context touches (git: a gap of at most 2 × context lines).
    let mut groups: Vec<Vec<Block>> = Vec::new();
    for blk in bs {
        match groups.last_mut() {
            Some(g) if blk.a_start - (g.last().unwrap().a_start + g.last().unwrap().a_len) <= 2 * c => g.push(blk),
            _ => groups.push(vec![blk]),
        }
    }
    let no_eol = |text: &str, lines: &[&str], i: i64| i == lines.len() as i64 - 1 && !text.is_empty() && !text.ends_with('\n');
    groups
        .iter()
        .map(|g| {
            let (first, last) = (g[0], *g.last().unwrap());
            let a_from = (first.a_start - c).max(0);
            let a_to = (al.len() as i64).min(last.a_start + last.a_len + c);
            let b_from = first.b_start - (first.a_start - a_from);
            let mut lines: Vec<String> = Vec::new();
            let (mut ai, mut bi) = (a_from, b_from);
            let context = |until: i64, ai: &mut i64, bi: &mut i64, lines: &mut Vec<String>| {
                while *ai < until {
                    lines.push(format!(" {}", al[*ai as usize]));
                    if no_eol(a, &al, *ai) || no_eol(b, &bl, *bi) {
                        lines.push(NO_EOL.into());
                    }
                    *ai += 1;
                    *bi += 1;
                }
            };
            for blk in g {
                context(blk.a_start, &mut ai, &mut bi, &mut lines);
                for _ in 0..blk.a_len {
                    lines.push(format!("-{}", al[ai as usize]));
                    if no_eol(a, &al, ai) {
                        lines.push(NO_EOL.into());
                    }
                    ai += 1;
                }
                for _ in 0..blk.b_len {
                    lines.push(format!("+{}", bl[bi as usize]));
                    if no_eol(b, &bl, bi) {
                        lines.push(NO_EOL.into());
                    }
                    bi += 1;
                }
            }
            context(a_to, &mut ai, &mut bi, &mut lines);
            let old_lines = a_to - a_from;
            let new_lines = bi - b_from;
            // git's convention: an empty side starts at the line before (0 for an empty file).
            Hunk {
                old_start: if old_lines != 0 { a_from + 1 + ao } else { a_from + ao },
                old_lines,
                new_start: if new_lines != 0 { b_from + 1 + bo } else { b_from + bo },
                new_lines,
                lines,
            }
        })
        .collect()
}

fn range(start: i64, n: i64) -> String {
    if n == 1 {
        start.to_string()
    } else {
        format!("{start},{n}")
    }
}

/// `@@ -l,s +l,s @@ <func_name>`.
pub fn hunk_header(h: &Hunk, func_name: Option<&str>) -> String {
    let tail = func_name.filter(|f| !f.is_empty()).map(|f| format!(" {f}")).unwrap_or_default();
    format!("@@ -{} +{} @@{tail}", range(h.old_start, h.old_lines), range(h.new_start, h.new_lines))
}

/// The diff of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    /// None: the file doesn't exist on that side (added, or deleted).
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    pub hunks: Vec<Hunk>,
    /// The `@@` header's trailing text for each hunk (git shows the enclosing function there).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub func_name: Option<String>,
}

/// The diff of one file, with `o.context` lines of context (git's default 3).
pub fn file_diff(path: &str, old_text: Option<&str>, new_text: Option<&str>, o: &HunkOptions) -> FileDiff {
    FileDiff {
        path: path.to_string(),
        old_text: old_text.map(str::to_string),
        new_text: new_text.map(str::to_string),
        hunks: hunks(old_text.unwrap_or(""), new_text.unwrap_or(""), o),
        func_name: None,
    }
}

/// git's text: `diff --git`, the file mode lines for added and deleted files, `---`/`+++`, the hunks. Empty when equal.
pub fn format_file_diff(d: &FileDiff) -> String {
    if d.hunks.is_empty() && d.old_text.is_some() && d.new_text.is_some() {
        return String::new();
    }
    let mut out = vec![format!("diff --git a/{0} b/{0}", d.path)];
    if d.old_text.is_none() {
        out.push("new file mode 100644".into());
    }
    if d.new_text.is_none() {
        out.push("deleted file mode 100644".into());
    }
    out.push(if d.old_text.is_none() { "--- /dev/null".into() } else { format!("--- a/{}", d.path) });
    out.push(if d.new_text.is_none() { "+++ /dev/null".into() } else { format!("+++ b/{}", d.path) });
    for h in &d.hunks {
        out.push(hunk_header(h, d.func_name.as_deref()));
        out.extend(h.lines.iter().cloned());
    }
    format!("{}\n", out.join("\n"))
}

/// Lines added and removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Counts {
    pub insertions: usize,
    pub deletions: usize,
}

pub fn counts(d: &FileDiff) -> Counts {
    let mut c = Counts::default();
    for l in d.hunks.iter().flat_map(|h| h.lines.iter()) {
        if l.starts_with('+') {
            c.insertions += 1;
        } else if l.starts_with('-') {
            c.deletions += 1;
        }
    }
    c
}

/// JavaScript's string length (UTF-16 code units), which the TypeScript build pads by.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// git's `--stat`: ` path | 4 ++--` lines, then ` 1 file changed, 2 insertions(+), 2 deletions(-)`. `width` defaults
/// to 60 in the TypeScript build.
pub fn format_stat(diffs: &[FileDiff], width: usize) -> String {
    let rows: Vec<(&str, Counts)> = diffs.iter().map(|d| (d.path.as_str(), counts(d))).collect();
    if rows.is_empty() {
        return String::new();
    }
    let name_w = rows.iter().map(|r| js_len(r.0)).max().unwrap_or(0);
    let max = rows.iter().map(|r| r.1.insertions + r.1.deletions).max().unwrap_or(0);
    let num_w = max.to_string().len();
    let bar = (width as i64 - name_w as i64 - num_w as i64 - 4).max(1) as usize;
    let scale = |n: usize| -> usize {
        if max > bar {
            let scaled = ((n * bar) as f64 / max as f64 + 0.5).floor() as usize;
            scaled.max(if n > 0 { 1 } else { 0 })
        } else {
            n
        }
    };
    let lines: Vec<String> = rows
        .iter()
        .map(|(p, c)| {
            let pad = " ".repeat(name_w - js_len(p));
            let total = (c.insertions + c.deletions).to_string();
            let line = format!(
                " {p}{pad} | {}{total} {}{}",
                " ".repeat(num_w.saturating_sub(total.len())),
                "+".repeat(scale(c.insertions)),
                "-".repeat(scale(c.deletions))
            );
            line.trim_end().to_string()
        })
        .collect();
    let ins: usize = rows.iter().map(|r| r.1.insertions).sum();
    let del: usize = rows.iter().map(|r| r.1.deletions).sum();
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let mut parts = vec![format!("{} file{} changed", rows.len(), plural(rows.len()))];
    if ins > 0 {
        parts.push(format!("{ins} insertion{}(+)", plural(ins)));
    }
    if del > 0 {
        parts.push(format!("{del} deletion{}(-)", plural(del)));
    }
    format!("{}\n {}\n", lines.join("\n"), parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modified_file_with_context() {
        let a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let b = "1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n10\n";
        let d = file_diff("f.txt", Some(a), Some(b), &HunkOptions::default());
        assert_eq!(
            format_file_diff(&d),
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+FIVE\n 6\n 7\n 8\n"
        );
        assert_eq!(counts(&d), Counts { insertions: 1, deletions: 1 });
    }

    #[test]
    fn added_and_deleted_files() {
        let add = file_diff("n.txt", None, Some("x\ny\n"), &HunkOptions::default());
        assert_eq!(format_file_diff(&add), "diff --git a/n.txt b/n.txt\nnew file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+x\n+y\n");
        let del = file_diff("n.txt", Some("x\n"), None, &HunkOptions::default());
        assert_eq!(format_file_diff(&del), "diff --git a/n.txt b/n.txt\ndeleted file mode 100644\n--- a/n.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n");
        assert_eq!(format_file_diff(&file_diff("s", Some("a\n"), Some("a\n"), &HunkOptions::default())), "");
    }

    #[test]
    fn missing_final_newline() {
        let d = file_diff("f", Some("a\nb"), Some("a\nc"), &HunkOptions::default());
        assert_eq!(d.hunks[0].lines, vec![" a", "-b", NO_EOL, "+c", NO_EOL]);
        // Only the final newline differs: the line diff sees equal lines, so no hunk (as in the TypeScript build;
        // git would show `-b` / `+b` / "\ No newline at end of file").
        let d = file_diff("f", Some("a\nb\n"), Some("a\nb"), &HunkOptions::default());
        assert!(d.hunks.is_empty());
    }

    #[test]
    fn distant_changes_make_two_hunks_and_near_ones_one() {
        let a: String = (1..=20).map(|i| format!("{i}\n")).collect();
        let b = a.replace("2\n", "two\n").replacen("19\n", "nineteen\n", 1);
        let h = hunks(&a, &b, &HunkOptions::default());
        assert_eq!(h.len(), 2);
        let near = a.replacen("5\n", "five\n", 1).replacen("11\n", "eleven\n", 1);
        assert_eq!(hunks(&a, &near, &HunkOptions::default()).len(), 1);
        let whole = hunks(&a, &near, &HunkOptions { context: Some(usize::MAX), ..Default::default() });
        assert_eq!((whole.len(), whole[0].old_lines, whole[0].new_lines), (1, 20, 20));
    }

    #[test]
    fn excerpt_line_numbers() {
        let h = hunks("a\nb\n", "a\nB\n", &HunkOptions { old_first_line: Some(10), new_first_line: Some(12), ..Default::default() });
        assert_eq!(hunk_header(&h[0], Some("def f():")), "@@ -10,2 +12,2 @@ def f():");
    }

    #[test]
    fn stat_lines() {
        let d1 = file_diff("src/app.py", Some("a\nb\n"), Some("A\nB\nC\n"), &HunkOptions::default());
        let d2 = file_diff("x", Some("q\n"), None, &HunkOptions::default());
        assert_eq!(format_stat(&[d1, d2], 60), " src/app.py | 5 +++--\n x          | 1 -\n 2 files changed, 3 insertions(+), 3 deletions(-)\n");
        let big = file_diff("f", Some(""), Some(&"x\n".repeat(100)), &HunkOptions::default());
        let s = format_stat(&[big], 20);
        assert_eq!(s, " f | 100 ++++++++++++\n 1 file changed, 100 insertions(+)\n");
    }
}
