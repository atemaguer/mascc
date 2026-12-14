//! Symbol-aware write-write judgement (policy `landing.ww: "symbol"`) and the one merge the
//! gate resolves itself.
//!
//! Two transactions that each add a new definition at the same place (both append a function to the end of a module)
//! conflict textually, yet the additions are independent when they define different names. Under 'symbol' such a pair
//! is a low ww finding, and `mascc land` builds the candidate by keeping both additions (target's first).

use std::collections::HashSet;

use mascc_stig_git::git::{touches, Hunk};
use mascc_stig_lang::parse::{lang_for, parses_cleanly, symbols_ready, Lang};
use mascc_stig_lang::symbols::extract_symbols;

use crate::symbolic::hunk_symbols;

fn is_insertion(h: &Hunk) -> bool {
    h.old.1 < h.old.0
}

/// Same overlap rule as the line-level ww check: an insertion touches the lines on either side of its anchor.
pub fn hunks_overlap(a: &Hunk, b: &Hunk) -> bool {
    touches(if is_insertion(a) { (a.old.0 - 1, a.old.0) } else { a.old }, b.old)
}

/// The new definitions a hunk adds, or None unless it is a pure insertion whose every non-blank line belongs to a
/// definition the old version didn't have.
fn added_definitions(h: &Hunk, before: &str, after: &str, lang: Lang) -> Option<Vec<String>> {
    if !is_insertion(h) {
        return None;
    }
    let syms = hunk_symbols(h, before, after, lang)?;
    if syms.is_empty() || !syms.iter().all(|s| s.base_range.is_none() && s.label.ends_with("(new)")) {
        return None;
    }
    Some(syms.into_iter().map(|s| s.qualname).collect())
}

/// New definitions on each side, in file order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConcurrentAdditions {
    pub mine: Vec<String>,
    pub theirs: Vec<String>,
}

/// Whether every overlapping pair of hunks is two insertions at the same anchor that add only new, differently named
/// definitions (names that the other side doesn't define anywhere either). None when not, when there is no overlap at
/// all, or when the language has no parser.
pub fn concurrent_additions(file: &str, mine: &[Hunk], theirs: &[Hunk], base: &str, mine_text: &str, theirs_text: &str) -> Option<ConcurrentAdditions> {
    let lang = lang_for(file)?;
    if !symbols_ready() {
        return None;
    }
    let mut out = ConcurrentAdditions::default();
    let mut overlaps = 0;
    for a in mine {
        for b in theirs {
            if !hunks_overlap(a, b) {
                continue;
            }
            overlaps += 1;
            if !is_insertion(a) || !is_insertion(b) || a.old.0 != b.old.0 {
                return None;
            }
            let am = added_definitions(a, base, mine_text, lang)?;
            let bt = added_definitions(b, base, theirs_text, lang)?;
            for n in am {
                if !out.mine.contains(&n) {
                    out.mine.push(n);
                }
            }
            for n in bt {
                if !out.theirs.contains(&n) {
                    out.theirs.push(n);
                }
            }
        }
    }
    if overlaps == 0 {
        return None;
    }
    let mine_names: HashSet<String> = extract_symbols(mine_text, lang).into_iter().map(|s| s.qualname).collect();
    let theirs_names: HashSet<String> = extract_symbols(theirs_text, lang).into_iter().map(|s| s.qualname).collect();
    if out.mine.iter().any(|n| theirs_names.contains(n)) || out.theirs.iter().any(|n| mine_names.contains(n)) {
        return None;
    }
    Some(out)
}

fn lines(text: &str) -> Vec<&str> {
    let mut l: Vec<&str> = text.split('\n').collect();
    if l.last() == Some(&"") {
        l.pop();
    }
    l
}

/// At least one unchanged line separates the two hunks, so applying both is what any 3-way merge would do.
fn apart(a: &Hunk, b: &Hunk) -> bool {
    let lo = |h: &Hunk| if is_insertion(h) { h.old.0 as f64 - 0.5 } else { h.old.0 as f64 };
    let hi = |h: &Hunk| if is_insertion(h) { h.old.0 as f64 - 0.5 } else { h.old.1 as f64 };
    hi(a) + 1.0 < lo(b) || hi(b) + 1.0 < lo(a)
}

/// Three-way merge of one file whose only conflicts are concurrent additions of new definitions: applies both sides'
/// hunks to the base, inserting ours (the target's) before theirs at a shared anchor. None when any pair of hunks is
/// neither apart nor such an addition, or when the result doesn't parse or lacks one of the added definitions.
pub fn merge_concurrent_additions(file: &str, base: &str, ours: &str, theirs: &str, ours_hunks: &[Hunk], theirs_hunks: &[Hunk]) -> Option<String> {
    let lang = lang_for(file)?;
    if !symbols_ready() {
        return None;
    }
    let eol = |t: &str| t.is_empty() || t.ends_with('\n');
    if eol(base) != eol(ours) || eol(base) != eol(theirs) {
        return None;
    }
    for a in ours_hunks {
        for b in theirs_hunks {
            let shared_anchor = is_insertion(a) && is_insertion(b) && a.old.0 == b.old.0;
            if !apart(a, b) && !shared_anchor {
                return None;
            }
        }
    }
    let adds = concurrent_additions(file, ours_hunks, theirs_hunks, base, ours, theirs)?;

    let (bl, ol, tl) = (lines(base), lines(ours), lines(theirs));
    let new_lines = |h: &Hunk, side: &[&str]| -> Vec<String> {
        if h.new.1 < h.new.0 {
            return Vec::new();
        }
        let s = ((h.new.0 - 1).max(0) as usize).min(side.len());
        let e = (h.new.1.max(0) as usize).min(side.len()).max(s);
        side[s..e].iter().map(|x| x.to_string()).collect()
    };
    let mut edits: Vec<(Hunk, Vec<String>, u8)> = ours_hunks.iter().map(|h| (*h, new_lines(h, &ol), 0)).collect();
    edits.extend(theirs_hunks.iter().map(|h| (*h, new_lines(h, &tl), 1)));
    // A stable sort: by anchor, insertions first, ours before theirs.
    edits.sort_by(|x, y| x.0.old.0.cmp(&y.0.old.0).then((is_insertion(&y.0) as i32).cmp(&(is_insertion(&x.0) as i32))).then(x.2.cmp(&y.2)));
    let mut out: Vec<String> = Vec::new();
    let mut next: i64 = 1; // next base line to copy
    for (h, text, _) in &edits {
        let start = h.old.0;
        while next < start {
            out.push(bl.get((next - 1) as usize).copied().unwrap_or("undefined").to_string());
            next += 1;
        }
        out.extend(text.iter().cloned());
        if !is_insertion(h) {
            next = h.old.1 + 1;
        }
    }
    while next <= bl.len() as i64 {
        out.push(bl[(next - 1) as usize].to_string());
        next += 1;
    }
    let merged = if out.is_empty() { String::new() } else { format!("{}{}", out.join("\n"), if eol(base) { "\n" } else { "" }) };

    if parses_cleanly(&merged, lang) != Some(true) {
        return None;
    }
    let names: HashSet<String> = extract_symbols(&merged, lang).into_iter().map(|s| s.qualname).collect();
    if !adds.mine.iter().chain(adds.theirs.iter()).all(|n| names.contains(n)) {
        return None;
    }
    Some(merged)
}
