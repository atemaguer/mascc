//! The landing check's `write_skew` rule, outgoing direction, for text files without a parser
//! (spec/findings.md "write_skew on text files"): the work removes or renames a name a file defines (a Markdown heading's
//! anchor, a key of a settings file), and lines the target added since the work's base still refer to it in the
//! merged result. The second lander of the recorded text sweeps: the feature lands first with new links to a heading,
//! then the disruptor lands its rename without updating those new links. The names rule is mascc-stig-lang's (`names`).

use indexmap::IndexSet;
use mascc_stig_core::types::{Caller, Other};
use mascc_stig_core::{Finding, Severity, TxnRow};
use mascc_stig_git::git::{changed_files, merge_base};
use mascc_stig_lang::names::{broken_refs, removed_names};
use mascc_stig_lang::parse::lang_for;

use crate::breakscallers::merge_text;
use crate::js::locale_compare;
use crate::si::{names_never_block, txn_change};
use crate::symbolic::{read_workspace, show_at, To};
use crate::{Db, Result};

/// A name the work removes or renames, and the lines of the merged result, added on the target since the work's base,
/// that still refer to it.
#[derive(Debug, Clone)]
pub struct BrokenRefs {
    /// The file that defined it.
    pub file: String,
    pub name: String,
    pub sites: Vec<Caller>,
}

/// Files of the target looked at for references, at most.
const MAX_FILES: usize = 400;

/// The references on the target that the work's removals break. `x`: the target tip. `merged`: the merge result (the
/// landing's candidate); without it (`mascc check`), a file the work also changed is merged in memory.
pub fn broken_references(db: &Db, cwd: &str, txn: &TxnRow, x: &str, merged: Option<&str>) -> Result<Vec<BrokenRefs>> {
    let Some(net) = txn_change(db, cwd, txn, x)? else { return Ok(vec![]) };
    if net.landed_in {
        return Ok(vec![]);
    }
    let from = net.from.as_str();
    let mine: Vec<String> = match &net.to {
        To::Commit(c) => changed_files(cwd, from, c),
        To::Workspace(w) => crate::workspaces::content(w).map(|c| c.changed_since(from)).unwrap_or_default(),
    };
    let my_text = |f: &str| -> Option<String> {
        match &net.to {
            To::Commit(c) => show_at(cwd, c, f),
            To::Workspace(w) => read_workspace(w, f),
        }
    };
    // The merged result's text of a file.
    let candidate = |f: &str| -> Option<String> {
        match merged {
            Some(m) => show_at(cwd, m, f),
            None if mine.iter().any(|p| p == f) => merge_text(show_at(cwd, from, f).as_deref(), my_text(f).as_deref(), show_at(cwd, x, f).as_deref()).or_else(|| my_text(f)),
            None => show_at(cwd, x, f),
        }
    };
    // What the work removes, in the files without a parser it changed (a parsed file's names are breakscallers').
    let mut removed: Vec<(String, String, String)> = Vec::new(); // (file, before, candidate text)
    for f in mine.iter().filter(|f| lang_for(f).is_none()) {
        let Some(before) = show_at(cwd, from, f) else { continue };
        let Some(after) = candidate(f) else { continue };
        if !removed_names(f, &before, &after, false).is_empty() {
            removed.push((f.clone(), before, after));
        }
    }
    if removed.is_empty() {
        return Ok(vec![]);
    }
    // The target's lines added since the work's first base, as the merged result has them.
    let first_base = txn.base_commit.as_deref().and_then(|b| merge_base(cwd, x, b)).unwrap_or_else(|| from.to_string());
    let theirs: IndexSet<String> = changed_files(cwd, &first_base, x).into_iter().take(MAX_FILES).collect();
    let mut lines: Vec<(String, i64, String)> = Vec::new();
    for p in &theirs {
        let Some(now) = candidate(p) else { continue };
        let was: std::collections::HashSet<String> = show_at(cwd, &first_base, p).unwrap_or_default().split('\n').map(str::to_string).collect();
        for (i, l) in now.split('\n').enumerate() {
            if !l.trim().is_empty() && !was.contains(l) {
                lines.push((p.clone(), i as i64 + 1, l.to_string()));
            }
        }
    }
    let mut out: Vec<BrokenRefs> = Vec::new();
    for (f, before, after) in &removed {
        for (i, n) in broken_refs(f, before, after, lines.iter().map(|(p, _, t)| (p.as_str(), t.as_str())), false) {
            let (p, line, text) = &lines[i];
            let site = Caller { path: p.clone(), line: *line, text: mascc_stig_lang::js::trim(text).to_string() };
            match out.iter_mut().find(|b| b.file == *f && b.name == n.text) {
                Some(b) => b.sites.push(site),
                None => out.push(BrokenRefs { file: f.clone(), name: n.text.clone(), sites: vec![site] }),
            }
        }
    }
    for b in &mut out {
        b.sites.sort_by(|a, c| locale_compare(&a.path, &c.path).then(a.line.cmp(&c.line)));
    }
    Ok(out)
}

/// The rule's findings: one per removed name, with the lines that still refer to it (`callers`). At `severity` for a
/// heading or a key; at most medium (it warns) for a definition in code of a language without a parser, whose names
/// are found by shape only (spec/findings.md).
pub fn breaks_references_findings(txn_id: i64, broken: &[BrokenRefs], target: &str, target_tip: &str, severity: Severity) -> Vec<Finding> {
    broken
        .iter()
        .map(|b| {
            let n = b.sites.len();
            let list = b.sites.iter().take(3).map(|s| format!("{}:{}", s.path, s.line)).collect::<Vec<_>>().join(", ");
            let more = if n > 3 { format!(" and {} more", n - 3) } else { String::new() };
            let message = format!(
                "{}: {target} has {} to `{}` that your change breaks (you removed or renamed it): {list}{more}. Update {} in your work, or keep `{}`",
                b.file,
                if n == 1 { "a reference".to_string() } else { format!("{n} references") },
                b.name,
                if n == 1 { "that reference" } else { "those references" },
                b.name
            );
            let severity = if names_never_block(&b.file) && severity.rank() > Severity::Medium.rank() { Severity::Medium } else { severity };
            let mut f = Finding::new("write_skew", severity, txn_id, &message);
            f.direction = Some("outgoing".into());
            f.path = Some(b.file.clone());
            f.precision = "names".into();
            f.other = Some(Other { commits: Some(vec![target_tip.to_string()]), ..Default::default() });
            f.symbols = Some(vec![b.name.clone()]);
            f.def_path = Some(b.file.clone());
            f.callers = Some(b.sites.clone());
            f
        })
        .collect()
}

/// The same rule's incoming direction by names, for work no hook saw: the target removed or renamed a
/// name a file without a parser defines (a heading's anchor, a key), and lines the work added still refer to it in the
/// merged result. With recorded reads, the stale-read rule judges this from what the agent read; without them, only
/// the diff can. `x`: the target tip; `merged`: the landing's candidate (None: merged in memory).
pub fn broken_incoming_references(db: &Db, cwd: &str, txn: &TxnRow, x: &str, merged: Option<&str>) -> Result<Vec<BrokenRefs>> {
    let Some(net) = txn_change(db, cwd, txn, x)? else { return Ok(vec![]) };
    if net.landed_in {
        return Ok(vec![]);
    }
    let from = net.from.as_str();
    let mine: Vec<String> = match &net.to {
        To::Commit(c) => changed_files(cwd, from, c),
        To::Workspace(w) => crate::workspaces::content(w).map(|c| c.changed_since(from)).unwrap_or_default(),
    };
    if mine.is_empty() {
        return Ok(vec![]);
    }
    let my_text = |f: &str| -> Option<String> {
        match &net.to {
            To::Commit(c) => show_at(cwd, c, f),
            To::Workspace(w) => read_workspace(w, f),
        }
    };
    let candidate = |f: &str| -> Option<String> {
        match merged {
            Some(m) => show_at(cwd, m, f),
            None if mine.iter().any(|p| p == f) => merge_text(show_at(cwd, from, f).as_deref(), my_text(f).as_deref(), show_at(cwd, x, f).as_deref()).or_else(|| my_text(f)),
            None => show_at(cwd, x, f),
        }
    };
    // What the target removed since the work's base, in its files without a parser.
    let mut removed: Vec<(String, String, String)> = Vec::new();
    for f in changed_files(cwd, from, x).into_iter().take(MAX_FILES).filter(|f| lang_for(f).is_none()) {
        let Some(before) = show_at(cwd, from, &f) else { continue };
        let Some(after) = candidate(&f) else { continue };
        if !removed_names(&f, &before, &after, false).is_empty() {
            removed.push((f, before, after));
        }
    }
    if removed.is_empty() {
        return Ok(vec![]);
    }
    // The work's added lines, as the merged result has them.
    let mut lines: Vec<(String, i64, String)> = Vec::new();
    for p in &mine {
        let (Some(now), Some(own)) = (candidate(p), my_text(p)) else { continue };
        let was: std::collections::HashSet<String> = show_at(cwd, from, p).unwrap_or_default().split('\n').map(str::to_string).collect();
        let added: std::collections::HashSet<&str> = own.split('\n').filter(|l| !was.contains(*l)).collect();
        for (i, l) in now.split('\n').enumerate() {
            if !l.trim().is_empty() && added.contains(l) {
                lines.push((p.clone(), i as i64 + 1, l.to_string()));
            }
        }
    }
    let mut out: Vec<BrokenRefs> = Vec::new();
    for (f, before, after) in &removed {
        for (i, n) in broken_refs(f, before, after, lines.iter().map(|(p, _, t)| (p.as_str(), t.as_str())), false) {
            let (p, line, text) = &lines[i];
            let site = Caller { path: p.clone(), line: *line, text: mascc_stig_lang::js::trim(text).to_string() };
            match out.iter_mut().find(|b| b.file == *f && b.name == n.text) {
                Some(b) => b.sites.push(site),
                None => out.push(BrokenRefs { file: f.clone(), name: n.text.clone(), sites: vec![site] }),
            }
        }
    }
    for b in &mut out {
        b.sites.sort_by(|a, c| locale_compare(&a.path, &c.path).then(a.line.cmp(&c.line)));
    }
    Ok(out)
}

/// The incoming direction's findings: one per name the target removed, with the work's lines that still refer to it.
pub fn incoming_references_findings(txn_id: i64, broken: &[BrokenRefs], target: &str, target_tip: &str) -> Vec<Finding> {
    broken
        .iter()
        .map(|b| {
            let n = b.sites.len();
            let list = b.sites.iter().take(3).map(|s| format!("{}:{}", s.path, s.line)).collect::<Vec<_>>().join(", ");
            let more = if n > 3 { format!(" and {} more", n - 3) } else { String::new() };
            let message = format!(
                "{}: {target} removed or renamed `{}`, and your change still refers to it: {list}{more}. Bring {target} in and update {}",
                b.file,
                b.name,
                if n == 1 { "that reference" } else { "those references" },
            );
            let severity = if names_never_block(&b.file) { Severity::Medium } else { Severity::High };
            let mut f = Finding::new("write_skew", severity, txn_id, &message);
            f.direction = Some("incoming".into());
            f.path = Some(b.sites.first().map(|s| s.path.clone()).unwrap_or_else(|| b.file.clone()));
            f.precision = "names".into();
            f.other = Some(Other { commits: Some(vec![target_tip.to_string()]), ..Default::default() });
            f.symbols = Some(vec![b.name.clone()]);
            f.def_path = Some(b.file.clone());
            f.callers = Some(b.sites.clone());
            f
        })
        .collect()
}
