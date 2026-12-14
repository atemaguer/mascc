//! Text for the agent of an attached work (spec/hooks.md "Text for an attached work's agent"). Its host relays what the
//! agent says to people, and the agent repeats what it reads: so its warnings carry no code a person would have to
//! look up. No `[<severity>]` and no `[<finding id>]` (both stay in the host's data, `rank` and `kind`), lines as
//! `line 4` and `lines 4–9` (not `L4`, `L4-9`), and no `for <requester>` when the other work is for the reader's own
//! requester (it says nothing to them). Every other reader (Claude Code, Codex, an SDK) keeps the block's format, which
//! human CLI output (`mascc check`, `status`) and `--json` share.

use std::sync::LazyLock;

use mascc_stig_core::NotificationRow;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use regex::{Captures, Regex};

/// The reader of `n` is an attached work's agent: its requester (`--for`), when its attach gave one.
pub fn reader(db: &SqliteStore, n: &NotificationRow) -> StoreResult<Option<Option<String>>> {
    let Some(t) = n.recipient_txn.map(|t| db.get_txn(t)).transpose()?.flatten() else { return Ok(None) };
    if t.workspace.kind != mascc_stig_core::workspace::ATTACHED {
        return Ok(None);
    }
    let labels: Option<serde_json::Value> = db.get_meta(&mascc_stig_git::attached::labels_key(&t.workspace.id))?.and_then(|j| serde_json::from_str(&j).ok());
    Ok(Some(labels.and_then(|v| v.get("for").and_then(serde_json::Value::as_str).map(str::to_string)).filter(|f| !f.trim().is_empty())))
}

static RANGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bL(\d+)(?:-(\d+))?\b").unwrap());

/// `L4` → `line 4`, `L4-9` → `lines 4–9`, in the text's sentences (not in its code: lines indented by four spaces, or
/// between backticks).
pub fn lines_in_words(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.starts_with("    ") {
                return line.to_string();
            }
            line.split('`')
                .enumerate()
                .map(|(i, part)| {
                    if i % 2 == 1 {
                        return part.to_string();
                    }
                    RANGE
                        .replace_all(part, |c: &Captures| match c.get(2) {
                            Some(b) if b.as_str() != &c[1] => format!("lines {}–{}", &c[1], b.as_str()),
                            _ => format!("line {}", &c[1]),
                        })
                        .into_owned()
                })
                .collect::<Vec<_>>()
                .join("`")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `text` without `for <requester>` in the other work's name (`builder (for local)` → `builder`, `builder (for local;
/// "Docs")` → `builder ("Docs")`): the reader works for the same person.
pub fn without_requester(text: &str, requester: &str) -> String {
    text.replace(&format!(" (for {requester})"), "").replace(&format!(" (for {requester}; "), " (")
}

static HUNK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@").unwrap());

/// The lines of a hunk header (`@@ -6,1 +6,1 @@`) in words, in the changed file: `line 6`, `lines 6–8`, or `after
/// line 5` for lines only removed. None: not a hunk header.
pub fn hunk_lines(header: &str) -> Option<String> {
    let c = HUNK.captures(header.trim())?;
    let start: u64 = c[1].parse().ok()?;
    let len: u64 = c.get(2).map_or(Some(1), |l| l.as_str().parse().ok())?;
    Some(match len {
        0 => format!("after line {start}"),
        1 => format!("line {start}"),
        n => format!("lines {start}–{}", start + n - 1),
    })
}

/// The words for mascc's notion of a snapshot (the version of the code a work started from), in a check's findings:
/// an attached work's agent repeats what it reads to people, who know their checkout, not mascc's snapshot.
static SNAPSHOT: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r" at your snapshot;", ";"),
        (r" (after|since) your snapshot\b", " $1 you started"),
        (r"a version other than your snapshot's", "a version other than the one you started from"),
        (r"before your snapshot was synced", "before your checkout was brought up to date"),
        (r"(?:that )?your snapshot didn't have", "that your checkout didn't have"),
        (r"from a different snapshot base", "from a different starting point"),
        (r"at your snapshot", "when you started"),
        (r"\b(?:your|their) snapshot\b", "your checkout"),
        (r"\bthe snapshot base\b", "the version you started from"),
    ]
    .into_iter()
    .map(|(p, by)| (Regex::new(p).unwrap(), by))
    .collect()
});

/// `text` without mascc's word "snapshot".
pub fn without_snapshot(text: &str) -> String {
    if !text.contains("snapshot") {
        return text.to_string();
    }
    let mut t = text.to_string();
    for (re, by) in SNAPSHOT.iter() {
        t = re.replace_all(&t, *by).into_owned();
    }
    t
}

/// The text of a warning for an attached work's agent whose requester is `requester`.
pub fn text(text: &str, requester: Option<&str>) -> String {
    let t = lines_in_words(&without_snapshot(text));
    match requester {
        Some(r) => without_requester(&t, r),
        None => t,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_become_words_and_the_readers_own_requester_goes() {
        assert_eq!(
            text("docs/words.txt: builder (for local) is also changing other lines of this file (before L4) in their uncommitted work.", Some("local")),
            "docs/words.txt: builder is also changing other lines of this file (before line 4) in their uncommitted work."
        );
        assert_eq!(text("a: bob is also changing L2 (you changed L2-5).", None), "a: bob is also changing line 2 (you changed lines 2–5).");
        assert_eq!(text("a: x (for Ada; \"Docs\") changed L3-3.", Some("Ada")), "a: x (\"Docs\") changed line 3.");
        assert_eq!(text("a: x (for Bob) changed URL4 and `L4`.\n    L5 = 1", Some("Ada")), "a: x (for Bob) changed URL4 and `L4`.\n    L5 = 1");
    }

    #[test]
    fn hunk_headers_and_snapshots_in_words() {
        assert_eq!(hunk_lines("@@ -6,1 +6,1 @@").as_deref(), Some("line 6"));
        assert_eq!(hunk_lines("@@ -6 +6 @@").as_deref(), Some("line 6"));
        assert_eq!(hunk_lines("@@ -6,2 +6,3 @@ fn x").as_deref(), Some("lines 6–8"));
        assert_eq!(hunk_lines("@@ -6,2 +5,0 @@").as_deref(), Some("after line 5"));
        assert_eq!(hunk_lines("line 6"), None);
        for (from, to) in [
            ("a.py: you read L4 at your snapshot; main has since changed L4", "a.py: you read line 4; main has since changed line 4"),
            ("main changed lines 3–4 (a05f1bb) after your snapshot, overlapping your change", "main changed lines 3–4 (a05f1bb) after you started, overlapping your change"),
            ("you read it before your snapshot was synced (a merge or rebase)", "you read it before your checkout was brought up to date (a merge or rebase)"),
            ("main added code using g in c.py that your snapshot didn't have", "main added code using g in c.py that your checkout didn't have"),
            ("bob is also changing this file (uncommitted, from a different snapshot base)", "bob is also changing this file (uncommitted, from a different starting point)"),
            ("you read a version other than your snapshot's (your own edits)", "you read a version other than the one you started from (your own edits)"),
        ] {
            assert_eq!(text(from, None), to);
            assert!(!text(from, None).contains("snapshot"));
        }
    }
}
