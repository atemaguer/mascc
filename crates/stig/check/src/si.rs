//! Snapshot-isolation validation of one transaction.
//!
//! Coordinates: every overlap judgement is made in the coordinates of the snapshot base B = merge-base(target, branch
//! tip). Both T's changes (B → workspace) and the target's changes (B → target tip) are diffed from B, so their "old"
//! sides line up. Reads are comparable when the agent read B's version of the file (version stamp = blob(B:path));
//! otherwise we fall back to file-level precision.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::Workspace;
use mascc_stig_core::ranges::Range;
use mascc_stig_core::types::Other;
use mascc_stig_core::{Finding, Severity, TxnRow};
use crate::gitcache::{diff_hunks, workspace_hunks};
use crate::workspaces;
use mascc_stig_git::git::{blob_hunks, changed_files, git_maybe, has_object, merge_base, rev_parse, sort_js, touches, Hunk};
use mascc_stig_lang::callers::{uses_peer_form, WorkLines};
use mascc_stig_lang::names::broken_refs;
use mascc_stig_lang::parse::{lang_for, symbols_ready};
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs, Resolution};
use mascc_stig_lang::symbols::{extract_symbols, signature_changes};
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::Store;

use crate::js::locale_compare;
use crate::lifecycle::{snapshot_of, Snapshot};
use crate::phantoms::{phantom_findings, Against, PhantomInput};
use crate::symbolic::{
    annotate_with_symbols, changed_returns, changed_signatures, hunk_symbols, own_footprint, read_workspace, return_contract, reverse_write_skew_findings,
    show_at, write_skew_findings, ChangedReturn, ChangedSignature, OwnFootprint, ReverseOther, ReverseSkewInput, SkewChange, SkewReturn, To,
    WriteSkewInput,
};
use crate::wwsymbols::{concurrent_additions, ConcurrentAdditions};
use crate::{Db, RepoContext, Result};

/// How reads are validated, how stale reads and ww overlaps get their severity (policy `landing.*`).
#[derive(Debug, Clone)]
pub struct SiOptions {
    pub target: String,
    /// Also compare against other open transactions' uncommitted work in their workspaces.
    pub live: bool,
    /// `landing.stale_reads`: 'symbol' (default), 'symbol-strict', 'lines'.
    pub stale_reads: String,
    /// `landing.ww`: 'symbol' (default) or 'lines'.
    pub ww: String,
    /// `landing.reads`: 'snapshot' (default) or 'read-committed'.
    pub reads: String,
    /// False when the `phantom` rule is off: the searches are not re-run.
    pub phantoms: bool,
}

impl SiOptions {
    pub fn new(target: &str) -> SiOptions {
        SiOptions { target: target.into(), live: false, stale_reads: "symbol".into(), ww: "symbol".into(), reads: "snapshot".into(), phantoms: true }
    }
}

#[derive(Debug, Clone)]
pub struct SiResult {
    pub snapshot: Snapshot,
    pub findings: Vec<Finding>,
    /// Files changed in T's workspace (per git) that no recorded write explains.
    pub unobserved_writes: Vec<String>,
    /// Files T changed relative to its snapshot base (per git).
    pub write_set: Vec<String>,
    pub predicates_evaluated: i64,
    pub predicates_unevaluable: i64,
}

/// One of T's file accesses (or a notice or refresh counted as a read: then `access_id` is between two real ones).
#[derive(Debug, Clone)]
pub struct FileAccess {
    pub access_id: f64,
    pub call_id: i64,
    pub mode: String,
    pub path: String,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub version_before: Option<String>,
    /// HEAD of the workspace when the call was made.
    pub head: Option<String>,
    /// When the call happened, as a store revision.
    pub ts: i64,
}

fn sev_order(s: Severity) -> u8 {
    3 - s.rank()
}

/// Findings by severity (high first), then by path (localeCompare): the order the TypeScript build sorts them in.
pub fn by_severity(a: &Finding, b: &Finding) -> std::cmp::Ordering {
    sev_order(a.severity)
        .cmp(&sev_order(b.severity))
        .then_with(|| locale_compare(a.path.as_deref().unwrap_or(""), b.path.as_deref().unwrap_or("")))
}

/// Sort findings as `findings.sort(bySeverity)` (a stable sort).
pub fn sort_by_severity(f: &mut [Finding]) {
    f.sort_by(by_severity);
}

/// T's own-snapshot file accesses (cross-workspace accesses are breaches, handled in breaches.rs).
fn own_file_accesses(db: &Db, txn: &TxnRow) -> Result<Vec<FileAccess>> {
    let mut st = db.conn().prepare_cached(
        "SELECT a.id AS accessId, a.call_id AS callId, a.mode, r.path, a.line_start AS lineStart, a.line_end AS lineEnd,
                a.version_before AS versionBefore, c.head_commit AS head, COALESCE(c.rev_post, c.rev_pre) AS ts
         FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
         WHERE c.txn_id = ? AND r.kind = 'file' AND r.scope = 'repo' AND a.mode IN ('read', 'write')
           AND (a.workspace_id IS NULL OR a.workspace_id = ?)
         ORDER BY a.id",
    )?;
    let rows = st.query_map(params![txn.id, txn.workspace.id], |r| {
        Ok(FileAccess {
            access_id: r.get::<_, i64>(0)? as f64,
            call_id: r.get(1)?,
            mode: r.get(2)?,
            path: r.get(3)?,
            line_start: r.get(4)?,
            line_end: r.get(5)?,
            version_before: r.get(6)?,
            head: r.get(7)?,
            ts: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub(crate) fn span(ranges: &[Range]) -> Option<Range> {
    if ranges.is_empty() {
        return None;
    }
    Some((ranges.iter().map(|r| r.0).min().unwrap(), ranges.iter().map(|r| r.1).max().unwrap()))
}

/// A zero-length hunk side (p, p-1) displays as "before line p".
pub(crate) fn fmt_range(r: Option<Range>) -> String {
    match r {
        None => "the file".into(),
        Some((a, b)) if b < a => format!("before L{a}"),
        Some((a, b)) if a == b => format!("L{a}"),
        Some((a, b)) => format!("L{a}-{b}"),
    }
}

pub(crate) fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

fn commit_list(commits: &[String]) -> String {
    commits.iter().map(|c| short(c)).collect::<Vec<_>>().join(", ")
}

pub fn commits_touching(cwd: &str, from: &str, to: &str, file: &str) -> Vec<String> {
    // A range without merges: every commit's own files, from one `git log` (path-limited rev-list simplifies merges, so
    // a range with them asks rev-list for each file).
    type Touched = Option<Vec<(String, HashSet<String>)>>;
    thread_local! {
        static RANGES: RefCell<HashMap<(String, String, String), Touched>> = RefCell::new(HashMap::new());
    }
    let key = (cwd.to_string(), from.to_string(), to.to_string());
    let cached = RANGES.with(|r| r.borrow().get(&key).cloned());
    let touched = match cached {
        Some(t) => t,
        None => {
            let range = format!("{from}..{to}");
            let linear = git_maybe(cwd, &["rev-list", "--merges", "--count", &range]).is_some_and(|n| n.trim() == "0");
            let t: Touched = if linear {
                git_maybe(cwd, &["-c", "core.quotePath=false", "log", "--reverse", "--no-renames", "--name-only", "--format=%x00%H", &range]).and_then(|out| {
                    let mut v = vec![];
                    for rec in out.split('\0').filter(|r| !r.is_empty()) {
                        let mut lines = rec.split('\n');
                        let hash = lines.next()?.trim().to_string();
                        let files: HashSet<String> = lines.filter(|l| !l.is_empty()).map(String::from).collect();
                        if files.iter().any(|f| f.starts_with('"')) {
                            return None; // a quoted (unusual) name: ask per file
                        }
                        v.push((hash, files));
                    }
                    Some(v)
                })
            } else {
                None
            };
            RANGES.with(|r| {
                let mut r = r.borrow_mut();
                if r.len() > 64 {
                    r.clear();
                }
                r.insert(key, t.clone());
            });
            t
        }
    };
    match touched {
        Some(v) => v.iter().filter(|(_, f)| f.contains(file)).map(|(h, _)| h.clone()).collect(),
        None => git_maybe(cwd, &["rev-list", "--reverse", &format!("{from}..{to}"), "--", file])
            .map(|o| o.split('\n').filter(|s| !s.is_empty()).map(String::from).collect())
            .unwrap_or_default(),
    }
}

/// `blobAt`: the blob id of `path` at `commit`.
pub fn blob_at(cwd: &str, commit: &str, path: &str) -> Option<String> {
    mascc_stig_git::git::blob_at(cwd, commit, path)
}

struct Overlap {
    mine: Vec<Range>,
    theirs: Vec<Range>,
}

fn hunk_overlap(mine: &[Hunk], theirs: &[Hunk]) -> Overlap {
    let (mut m, mut t) = (vec![], vec![]);
    for a in mine {
        for b in theirs {
            let ao = if a.old.1 < a.old.0 { (a.old.0 - 1, a.old.0) } else { a.old };
            if touches(ao, b.old) {
                m.push(a.old);
                t.push(b.old);
            }
        }
    }
    Overlap { mine: m, theirs: t }
}

fn read_touches(read: Range, theirs: &[Hunk]) -> Vec<Range> {
    theirs.iter().filter(|h| touches(read, h.old)).map(|h| h.old).collect()
}

fn uniq(ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut seen = IndexSet::new();
    for i in ids {
        seen.insert(i);
    }
    seen.into_iter().collect()
}

fn commits_other(commits: Vec<String>) -> Option<Other> {
    Some(Other { commits: Some(commits), ..Default::default() })
}

fn txn_other(txn_id: i64, workspace: Option<&str>) -> Option<Other> {
    // Another host's workspace has no directory here (its locator is machine-local, not exported): named by its work.
    Some(Other { txn_id: Some(txn_id), workspace: workspace.filter(|w| !w.is_empty()).map(String::from), ..Default::default() })
}

#[allow(clippy::too_many_arguments)]
fn finding(
    kind: &str, severity: Severity, txn_id: i64, path: &str, lines: Option<Range>, other_lines: Option<Range>, precision: &str, live: bool,
    other: Option<Other>, call_ids: Vec<i64>, message: String,
) -> Finding {
    let mut f = Finding::new(kind, severity, txn_id, &message);
    f.path = Some(path.into());
    f.lines = lines;
    f.other_lines = other_lines;
    f.precision = precision.into();
    f.live = live;
    f.other = other;
    f.call_ids = call_ids;
    f
}

/// "wt (branch)": how a peer's workspace is named in messages.
fn peer_name(u: &TxnRow) -> String {
    format!("{}{}", u.workspace.short_name(), u.branch.as_deref().map(|b| format!(" ({b})")).unwrap_or_default())
}

/// The work's changed lines, owned (callers borrow them as `WorkLines`).
#[derive(Debug, Clone)]
pub struct OwnedWork {
    pub path: String,
    pub content: String,
    pub lines: HashSet<usize>,
}

pub fn borrow_work(w: &[OwnedWork]) -> Vec<WorkLines<'_>> {
    w.iter().map(|w| WorkLines { path: &w.path, content: &w.content, lines: &w.lines }).collect()
}

/// `usesPeerForm(defFile, before, after, name, work)` with src/compat.ts's type-use judge.
pub fn peer_form(def_file: &str, before: Option<&str>, after: Option<&str>, name: &str, work: &[OwnedWork], strict: bool) -> Option<bool> {
    uses_peer_form(def_file, before, after, name, &borrow_work(work), strict, &crate::compat::type_use_judge)
}

/// The open peers that live comparisons look at: open, in another workspace, whose content its kind can read; each
/// with its workspace.
fn live_peers<'a>(open: &'a [TxnRow], txn: &TxnRow) -> impl Iterator<Item = (&'a TxnRow, Workspace)> + 'a {
    let (id, ws) = (txn.id, txn.workspace.id.clone());
    open.iter().filter(move |u| u.id != id && u.workspace.id != ws).filter_map(|u| workspaces::content(&u.workspace).map(|_| (u, u.workspace.clone())))
}

/// The files that differ in a workspace from `base` (none when it can't be read).
fn ws_changed(ws: &Workspace, base: &str) -> Vec<String> {
    workspaces::content(ws).map(|c| c.changed_since(base)).unwrap_or_default()
}

/// Where a workspace's own work starts with respect to the target tip `x`, for the work at `tip`.
fn ws_base(repo_cwd: &str, x: &str, ws: &Workspace, tip: &str) -> Option<String> {
    match workspaces::content(ws) {
        Some(c) => c.base(x, Some(tip)),
        None => merge_base(repo_cwd, x, tip),
    }
}

pub fn validate_si(db: &Db, ctx: &RepoContext, txn: &TxnRow, opts: &SiOptions) -> Result<SiResult> {
    let snapshot = snapshot_of(ctx, txn, &opts.target);
    let mut out =
        SiResult { snapshot: snapshot.clone(), findings: vec![], unobserved_writes: vec![], write_set: vec![], predicates_evaluated: 0, predicates_unevaluable: 0 };
    let wt = &txn.workspace;
    let (Some(b), Some(x)) = (snapshot.base.clone(), snapshot.target_tip.clone()) else { return Ok(out) };
    if workspaces::content(wt).is_none() {
        return Ok(out);
    }
    let (b, x) = (b.as_str(), x.as_str());
    let repo_cwd = ctx.cwd();
    let repo_cwd = repo_cwd.as_str();

    let accesses = own_file_accesses(db, txn)?;
    let recorded_writes: HashSet<&str> = accesses.iter().filter(|a| a.mode == "write").map(|a| a.path.as_str()).collect();
    out.write_set = ws_changed(wt, b);
    out.unobserved_writes = out.write_set.iter().filter(|f| !recorded_writes.contains(f.as_str())).cloned().collect();
    let write_set: IndexSet<String> = out.write_set.iter().cloned().collect();
    let has_writes = !write_set.is_empty();
    let footprint: RefCell<Option<std::rc::Rc<OwnFootprint>>> = RefCell::new(None);
    let ws_vec = out.write_set.clone();
    let own = || -> std::rc::Rc<OwnFootprint> {
        footprint.borrow_mut().get_or_insert_with(|| std::rc::Rc::new(own_footprint(repo_cwd, b, wt, &ws_vec))).clone()
    };
    let lines_cell: RefCell<Option<std::rc::Rc<OwnLines>>> = RefCell::new(None);
    let own_lines = || -> std::rc::Rc<OwnLines> { lines_cell.borrow_mut().get_or_insert_with(|| std::rc::Rc::new(own_changed_lines(repo_cwd, b, wt, &ws_vec))).clone() };
    let calls_for = |file: &str, mode: Option<&str>| -> Vec<i64> {
        uniq(accesses.iter().filter(|a| a.path == file && mode.is_none_or(|m| a.mode == m)).map(|a| a.call_id))
    };

    // ---- committed concurrent work: target changes since the snapshot base ----
    let target_changed: IndexSet<String> = if b == x { IndexSet::new() } else { changed_files(repo_cwd, b, x).into_iter().collect() };
    let mut ww_files: HashSet<String> = HashSet::new();

    let mut ww_list: Vec<String> = write_set.iter().filter(|f| target_changed.contains(*f)).cloned().collect();
    sort_js(&mut ww_list);
    // A file the work moved (deleted here, added elsewhere with mostly the same lines): its change is the one from its
    // old text to its new one, not a deletion of every line; git's merge brings the target's change to the new path.
    let moves = {
        let deleted: Vec<(String, String)> =
            ww_list.iter().filter(|f| read_workspace(wt, f).is_none()).filter_map(|f| show_at(repo_cwd, b, f).map(|t| (f.clone(), t))).collect();
        let added: Vec<(String, String)> = if deleted.is_empty() {
            vec![]
        } else {
            write_set.iter().filter(|f| show_at(repo_cwd, b, f).is_none()).filter_map(|f| read_workspace(wt, f).map(|t| (f.clone(), t))).collect()
        };
        crate::moves::moved_files(&deleted, &added)
    };
    for file in &ww_list {
        ww_files.insert(file.clone());
        let moved_text = moves.get(file).and_then(|q| read_workspace(wt, q));
        let mine = match (&moved_text, show_at(repo_cwd, b, file)) {
            (Some(now), Some(was)) => crate::moves::text_hunks(&was, now),
            _ => workspace_hunks(wt, b, file),
        };
        let theirs = diff_hunks(repo_cwd, b, x, file);
        let commits = commits_touching(repo_cwd, b, x, file);
        let ov = hunk_overlap(&mine, &theirs);
        let overlapping = !ov.mine.is_empty();
        let adds = if overlapping && opts.ww != "lines" {
            additions_of(file, &mine, &theirs, show_at(repo_cwd, b, file), read_workspace(wt, file).or_else(|| moved_text.clone()), show_at(repo_cwd, x, file))
        } else {
            None
        };
        if let Some(adds) = adds {
            let lead = format!("you and {} ({}) both added new definitions at the same place", opts.target, commit_list(&commits));
            out.findings.push(additions_finding(txn.id, file, &ov, &adds, commits_other(commits), calls_for(file, Some("write")), false, &lead));
            continue;
        }
        let mine_old: Vec<Range> = mine.iter().map(|h| h.old).collect();
        let theirs_old: Vec<Range> = theirs.iter().map(|h| h.old).collect();
        let message = if overlapping {
            format!(
                "{file}: you changed {} and {} changed {} since your snapshot ({}) — first-committer-wins conflict",
                fmt_range(span(&ov.mine)),
                opts.target,
                fmt_range(span(&ov.theirs)),
                commit_list(&commits)
            )
        } else {
            format!(
                "{file}: you and {} ({}) both changed this file, in disjoint lines — likely auto-mergeable, review the combination",
                opts.target,
                commit_list(&commits)
            )
        };
        out.findings.push(finding(
            "ww",
            if overlapping { Severity::High } else { Severity::Low },
            txn.id,
            file,
            span(if overlapping { &ov.mine } else { &mine_old }),
            span(if overlapping { &ov.theirs } else { &theirs_old }),
            "lines",
            false,
            commits_other(commits),
            calls_for(file, Some("write")),
            message,
        ));
    }

    let per_read = opts.reads == "read-committed";
    let informed = informer(db, txn, repo_cwd, b, wt, &ws_vec, opts.stale_reads != "lines");
    let noticed = if per_read { notice_reads(db, txn, repo_cwd, x, &informed)? } else { vec![] };
    if per_read {
        let work_cell: RefCell<Option<std::rc::Rc<Vec<OwnedWork>>>> = RefCell::new(None);
        let work = || work_cell.borrow_mut().get_or_insert_with(|| std::rc::Rc::new(work_lines(repo_cwd, b, wt, &ws_vec))).clone();
        let refreshed = refresh_reads(db, txn, repo_cwd, x, &accesses)?;
        let all: Vec<FileAccess> = accesses.iter().cloned().chain(noticed.iter().cloned()).chain(refreshed).collect();
        let f = per_read_findings(repo_cwd, b, x, opts, &all, &ww_files, has_writes, &own, &own_lines, txn.id, &informed);
        out.findings.extend(f);
        let f = notice_read_findings(db, txn, repo_cwd, x, &own, has_writes, &work)?;
        out.findings.extend(f);
    }

    // Stale reads (rw-antidependencies) against committed target changes.
    let mut reads_by_file: IndexMap<String, Vec<&FileAccess>> = IndexMap::new();
    if !per_read {
        for a in &accesses {
            if a.mode != "read" || !target_changed.contains(&a.path) || ww_files.contains(&a.path) {
                continue;
            }
            reads_by_file.entry(a.path.clone()).or_default().push(a);
        }
    }
    let mut files: Vec<(String, Vec<&FileAccess>)> = reads_by_file.into_iter().collect();
    files.sort_by(|a, b| locale_compare(&a.0, &b.0));
    for (file, reads) in &files {
        let file = file.as_str();
        let target_blob = blob_at(repo_cwd, x, file);
        let base_blob = blob_at(repo_cwd, b, file);
        let stale: Vec<&FileAccess> = reads.iter().copied().filter(|r| r.version_before != target_blob).collect();
        if stale.is_empty() {
            continue; // agent already read the target's current version
        }
        let commits = commits_touching(repo_cwd, b, x, file);
        let theirs = diff_hunks(repo_cwd, b, x, file);
        let theirs_old: Vec<Range> = theirs.iter().map(|h| h.old).collect();
        let at_base: Vec<&FileAccess> = stale.iter().copied().filter(|r| r.version_before.is_some() && r.version_before == base_blob).collect();
        let other: Vec<&FileAccess> = stale.iter().copied().filter(|r| !at_base.iter().any(|a| std::ptr::eq(*a, *r))).collect();

        let (mut mine_hit, mut theirs_hit) = (vec![], vec![]);
        let mut whole_file_read = false;
        for r in &at_base {
            let (Some(ls), Some(le)) = (r.line_start, r.line_end) else {
                whole_file_read = true;
                continue;
            };
            let hit = read_touches((ls, le), &theirs);
            if !hit.is_empty() {
                mine_hit.push((ls, le));
                theirs_hit.extend(hit);
            }
        }
        let call_ids = uniq(stale.iter().map(|r| r.call_id));
        let clist = commit_list(&commits);
        let by_symbol = if opts.stale_reads != "lines" && !at_base.is_empty() {
            symbol_stale_read(file, &theirs, &at_base, &own(), has_writes, show_at(repo_cwd, b, file).as_deref(), show_at(repo_cwd, x, file).as_deref(), opts.stale_reads == "symbol-strict")
        } else {
            None
        };
        if let Some(bs) = by_symbol {
            let mut f = finding(
                "stale_read",
                bs.severity,
                txn.id,
                file,
                span(&bs.mine),
                span(&bs.theirs),
                "symbol",
                false,
                commits_other(commits.clone()),
                call_ids,
                format!(
                    "{file}: you read {} at your snapshot; {} has since changed {} ({clist}) — {}",
                    fmt_range(span(&bs.mine)),
                    opts.target,
                    fmt_range(span(&bs.theirs)),
                    bs.why
                ),
            );
            f.symbols = Some(bs.symbols);
            out.findings.push(f);
        } else if !mine_hit.is_empty() || (whole_file_read && !theirs.is_empty()) {
            let theirs_span = span(if theirs_hit.is_empty() { &theirs_old } else { &theirs_hit });
            // A file without a parser: the text rule (names), not the lines alone.
            let text = (lang_for(file).is_none() && opts.stale_reads != "lines").then(|| {
                let dep = match show_at(repo_cwd, b, file) {
                    Some(bt) => text_dependence(file, &bt, show_at(repo_cwd, x, file).as_deref().unwrap_or(""), &own_lines()),
                    None => vec![],
                };
                let (sev, why) = text_stale(file, &dep, true, has_writes, &opts.target);
                (sev, why, if has_writes { dependence_names(&dep) } else { None })
            });
            let severity = match &text {
                Some((sev, _, _)) => *sev,
                None if has_writes => Severity::High,
                None => Severity::Medium,
            };
            out.findings.push(finding(
                "stale_read",
                severity,
                txn.id,
                file,
                span(&mine_hit),
                theirs_span,
                if text.is_some() { "names" } else if mine_hit.is_empty() { "file" } else { "lines" },
                false,
                commits_other(commits.clone()),
                call_ids,
                format!(
                    "{file}: you read {} at your snapshot; {} has since changed {} ({clist}){}",
                    fmt_range(span(&mine_hit)),
                    opts.target,
                    fmt_range(theirs_span),
                    text.as_ref().map(|(_, w, _)| w.as_str()).unwrap_or("")
                ),
            ));
            if let Some((_, _, names)) = text {
                out.findings.last_mut().unwrap().symbols = names;
            }
        } else if !at_base.is_empty() {
            let read_lines: Vec<Range> = at_base.iter().filter_map(|r| r.line_start.map(|s| (s, r.line_end.unwrap_or(s)))).collect();
            out.findings.push(finding(
                "stale_read",
                Severity::Low,
                txn.id,
                file,
                span(&read_lines),
                span(&theirs_old),
                "lines",
                false,
                commits_other(commits.clone()),
                call_ids,
                format!("{file}: {} changed {} ({clist}), outside the lines you read", opts.target, fmt_range(span(&theirs_old))),
            ));
        }
        if !other.is_empty() {
            // Read a version that is neither the snapshot base nor the target: the agent's own edits, or a pre-refresh
            // snapshot. Under 'symbol', compare the version actually read with the target.
            let dep = if opts.stale_reads != "lines" { used_since_read(file, reads, target_blob.as_deref(), x, &own(), has_writes, repo_cwd, &informed) } else { None };
            let ids = uniq(other.iter().map(|r| r.call_id));
            if let Some(dep) = dep {
                let mut f = finding(
                    "stale_read",
                    Severity::High,
                    txn.id,
                    file,
                    None,
                    None,
                    "symbol",
                    false,
                    commits_other(commits.clone()),
                    ids,
                    format!(
                        "{file}: you read a version other than your snapshot's (your own edits, or before a rebase); {} changed since that version — {}",
                        dep.symbols.join(", "),
                        dep.why
                    ),
                );
                f.symbols = Some(dep.symbols);
                out.findings.push(f);
            } else {
                out.findings.push(finding(
                    "stale_read",
                    Severity::Medium,
                    txn.id,
                    file,
                    None,
                    None,
                    "file",
                    false,
                    commits_other(commits.clone()),
                    ids,
                    format!("{file}: you read a version other than your snapshot's (your own edits, or before a rebase); {} has since changed it ({clist})", opts.target),
                ));
            }
        }
    }

    // Reads from before a snapshot refresh, of files the target hasn't changed since the (new) base.
    if !per_read && opts.stale_reads != "lines" && symbols_ready() {
        let refresh_cell: RefCell<Option<Vec<RefreshPoint>>> = RefCell::new(None);
        let mut pre: IndexMap<String, Vec<&FileAccess>> = IndexMap::new();
        for a in &accesses {
            if a.mode != "read" || a.version_before.is_none() || target_changed.contains(&a.path) || write_set.contains(&a.path) {
                continue;
            }
            pre.entry(a.path.clone()).or_default().push(a);
        }
        let mut files: Vec<(String, Vec<&FileAccess>)> = pre.into_iter().collect();
        files.sort_by(|a, b| locale_compare(&a.0, &b.0));
        for (file, reads) in &files {
            let target_blob = blob_at(repo_cwd, x, file);
            let before: Vec<&&FileAccess> = reads.iter().filter(|r| r.version_before != target_blob).collect();
            if before.is_empty() {
                continue;
            }
            if lang_for(file).is_none() {
                // A file without a parser: the text rule, from each version read to the target's.
                let Some(tb) = target_blob.as_deref() else { continue };
                if !has_writes {
                    continue;
                }
                let points = refresh_cell.borrow_mut().get_or_insert_with(|| refresh_points(db, txn.id, repo_cwd, x).unwrap_or_default()).clone();
                // Each version read before a refresh, judged at the first refresh after the read (or a later read of
                // the target's version): cleared when the work's lines no longer refer to what that change removed.
                let stale: Vec<&&&FileAccess> = before
                    .iter()
                    .filter(|r| {
                        let at = reads.iter().filter(|r2| r2.ts > r.ts && r2.version_before.as_deref() == Some(tb)).map(|r2| r2.ts).chain(points.iter().filter(|p| p.ts > r.ts).map(|p| p.ts)).min().unwrap_or(i64::MAX);
                        !informed(file, r.version_before.as_deref(), tb, at)
                    })
                    .collect();
                if stale.is_empty() {
                    continue;
                }
                let xt = show_at(repo_cwd, x, file).unwrap_or_default();
                let versions: IndexSet<&str> = stale.iter().filter_map(|r| r.version_before.as_deref()).collect();
                let dep: Vec<(String, String, i64)> =
                    versions.into_iter().filter_map(|v| mascc_stig_git::batch::blob(repo_cwd, v)).flat_map(|seen| text_dependence(file, &seen, &xt, &own_lines())).collect();
                if dep.is_empty() {
                    continue;
                }
                // What the agent read: only versions before the sync, or main's current one too since (then re-reading
                // again changes nothing: only the lines that name what main removed matter).
                let when = if reads.iter().any(|r| r.version_before.as_deref() == Some(tb)) {
                    format!("you read an older version before your snapshot was synced (a merge or rebase), and {}'s current one since", opts.target)
                } else {
                    format!("you read it before your snapshot was synced (a merge or rebase); {} changed it since that version", opts.target)
                };
                let (severity, todo) = if names_never_block(file) {
                    (Severity::Medium, "; mascc has no parser for this language, so it does not block: check those lines".to_string())
                } else {
                    (Severity::High, format!(": update those lines to what {} has now (re-reading the file does not clear this)", opts.target))
                };
                let mut f = finding(
                    "stale_read",
                    severity,
                    txn.id,
                    file,
                    None,
                    None,
                    "names",
                    false,
                    commits_other(snapshot.concurrent_commits.clone()),
                    uniq(before.iter().map(|r| r.call_id)),
                    format!("{file}: {when} — your change refers to {}, which {} removed or renamed{todo}", dependence_list(&dep), opts.target),
                );
                f.symbols = dependence_names(&dep);
                out.findings.push(f);
                continue;
            }
            // A merge of the target into the workspace after the read (mascc's automatic sync, or the agent's own) that
            // brought the target's version of the file in is a view of it, as a read of that version is: the lines
            // written after it rest on it (the resting rule counts it the same way; the sync's message names what it
            // changed). Reported by the branch-coord worker: a sync between the agent's read and its write.
            if let Some(tb) = target_blob.as_deref() {
                let first = before.iter().map(|r| r.ts).min().unwrap_or(i64::MAX);
                let stale_version = before.iter().find_map(|r| r.version_before.as_deref());
                let points = refresh_cell.borrow_mut().get_or_insert_with(|| refresh_points(db, txn.id, repo_cwd, x).unwrap_or_default()).clone();
                if points.iter().any(|p| p.ts > first && blob_at(repo_cwd, &p.head, file).as_deref() == Some(tb) && informed(file, stale_version, tb, p.ts)) {
                    continue;
                }
            }
            let Some(dep) = used_since_read(file, reads, target_blob.as_deref(), x, &own(), has_writes, repo_cwd, &informed) else { continue };
            let mut f = finding(
                "stale_read",
                Severity::High,
                txn.id,
                file,
                None,
                None,
                "symbol",
                false,
                commits_other(snapshot.concurrent_commits.clone()),
                uniq(before.iter().map(|r| r.call_id)),
                format!(
                    "{file}: you read it before your snapshot was synced (a merge or rebase); {} changed since that version — {}: re-read it and update your change",
                    dep.symbols.join(", "),
                    dep.why
                ),
            );
            f.symbols = Some(dep.symbols);
            out.findings.push(f);
        }
    }

    let open = if opts.live { db.list_txns(Some("open"), None)? } else { vec![] };
    if opts.live {
        let f = live_findings(ctx, txn, b, x, &accesses, &write_set, &ww_files, &opts.ww, &open);
        out.findings.extend(f);
    }

    // M2b: symbol-level write skew and annotations.
    if symbols_ready() {
        let returns_only = |rs: &[ChangedReturn], c: &ChangedSignature| !rs.iter().any(|r| r.change.file == c.file && r.change.name == c.qualname);
        let all_reads: Vec<&FileAccess> = accesses.iter().chain(noticed.iter()).collect();
        let saw_return = |r: &ChangedReturn| -> bool {
            let now = return_contract(Some(&r.after), &r.change.file, &r.change.name);
            all_reads.iter().any(|a| {
                a.mode == "read"
                    && a.path == r.change.file
                    && a.version_before.as_ref().is_some_and(|v| {
                        return_contract(mascc_stig_git::batch::blob(repo_cwd, v).as_deref(), &r.change.file, &r.change.name) == now
                    })
            })
        };
        let x_to = To::Commit(x.to_string());
        let changed_list: Vec<String> = target_changed.iter().cloned().collect();
        let landed_returns = changed_returns(repo_cwd, b, &changed_list, &x_to);
        let mut returns: Vec<SkewReturn> = landed_returns
            .iter()
            .map(|change| SkewReturn {
                change: change.clone(),
                other: commits_other(commits_touching(repo_cwd, b, x, &change.change.file)),
                live: false,
                who: opts.target.clone(),
                seen: saw_return(change),
            })
            .collect();
        let mut changes: Vec<SkewChange> = changed_signatures(repo_cwd, b, &changed_list, &x_to)
            .into_iter()
            .filter(|c| returns_only(&landed_returns, c))
            .map(|c| {
                let other = commits_other(commits_touching(repo_cwd, b, x, &c.file));
                // per-read: T was told about this signature (a notice-read of the version that landed). Its code may be
                // written for it, but a use the new signature can't take is still broken (write_skew_findings).
                let seen = noticed.iter().any(|n| {
                    n.path == c.file && n.version_before.as_ref().is_some_and(|v| signature_in(repo_cwd, v, &c.file, &c.qualname) == c.after)
                });
                SkewChange { change: c, other, live: false, who: opts.target.clone(), seen }
            })
            .collect();
        if opts.live {
            for (u, u_wt) in live_peers(&open, txn) {
                let Some(u_tip) = workspaces::head(&u_wt) else { continue };
                let Some(u_base) = ws_base(repo_cwd, x, &u_wt, &u_tip) else { continue };
                let who = format!("{}, uncommitted,", peer_name(u));
                let u_files = ws_changed(&u_wt, &u_base);
                let u_to = To::Workspace(u_wt.clone());
                let u_returns = changed_returns(repo_cwd, &u_base, &u_files, &u_to);
                for change in changed_signatures(repo_cwd, &u_base, &u_files, &u_to).into_iter().filter(|c| returns_only(&u_returns, c)) {
                    changes.push(SkewChange { change, other: txn_other(u.id, Some(u.locator())), live: true, who: who.clone(), seen: false });
                }
                for change in u_returns {
                    returns.push(SkewReturn { change, other: txn_other(u.id, Some(u.locator())), live: true, who: who.clone(), seen: false });
                }
            }
        }
        let wcalls = |f: &str| calls_for(f, Some("write"));
        let f = write_skew_findings(&WriteSkewInput { txn, repo_cwd, base: b, write_set: &out.write_set, changes, returns, call_ids_for: &wcalls });
        out.findings.extend(f);
        // Reverse direction: my signature change vs others' new uses of the symbol.
        let mut others: Vec<ReverseOther> = vec![];
        if b != x {
            others.push(ReverseOther {
                files: changed_list.clone(),
                from: b.to_string(),
                to: x_to.clone(),
                other: commits_other(snapshot.concurrent_commits.clone()),
                live: false,
                who: opts.target.clone(),
            });
        }
        if opts.live {
            for (u, u_wt) in live_peers(&open, txn) {
                let Some(u_tip) = workspaces::head(&u_wt) else { continue };
                let Some(u_base) = ws_base(repo_cwd, x, &u_wt, &u_tip) else { continue };
                others.push(ReverseOther {
                    files: ws_changed(&u_wt, &u_base),
                    from: u_base,
                    to: To::Workspace(u_wt.clone()),
                    other: txn_other(u.id, Some(u.locator())),
                    live: true,
                    who: format!("{}, uncommitted,", peer_name(u)),
                });
            }
        }
        let f = reverse_write_skew_findings(&ReverseSkewInput { txn, repo_cwd, base: b, write_set: &out.write_set, others, call_ids_for: &wcalls });
        out.findings.extend(f);
        annotate_with_symbols(&mut out.findings, repo_cwd, b);
    }

    // M2c: phantoms — re-run T's searches at the base and at the target (and, with --live, in peers' workspaces).
    let touching = |f: &str| commits_touching(repo_cwd, b, x, f);
    let mut against: Vec<Against> = vec![];
    if b != x {
        let n = snapshot.concurrent_commits.len();
        against.push(Against::Commit {
            commit: x.to_string(),
            label: format!("{} ({n} commit{} since your snapshot)", opts.target, if n == 1 { "" } else { "s" }),
            commits_touching: &touching,
        });
    }
    if opts.live {
        for (u, u_wt) in live_peers(&open, txn) {
            let Some(u_tip) = workspaces::head(&u_wt) else { continue };
            if ws_base(repo_cwd, x, &u_wt, &u_tip).as_deref() != Some(b) {
                continue; // only comparable from the same snapshot base
            }
            against.push(Against::Workspace { workspace: u_wt.clone(), label: format!("{}'s uncommitted work", peer_name(u)), txn_id: u.id });
        }
    }
    if opts.phantoms {
        let ws: HashSet<String> = write_set.iter().cloned().collect();
        for a in against {
            let ph = phantom_findings(db, &PhantomInput { txn, repo_cwd, base: b, against: a, write_set: &ws, has_writes })?;
            out.findings.extend(ph.findings);
            out.predicates_evaluated = out.predicates_evaluated.max(ph.evaluated);
            out.predicates_unevaluable = out.predicates_unevaluable.max(ph.unevaluable);
        }
    }
    sort_by_severity(&mut out.findings);
    Ok(out)
}

/// Compare T with other open transactions' uncommitted (and unintegrated) work in their workspaces.
#[allow(clippy::too_many_arguments)]
fn live_findings(
    ctx: &RepoContext, txn: &TxnRow, b: &str, x: &str, accesses: &[FileAccess], write_set: &IndexSet<String>, ww_files: &HashSet<String>, ww: &str,
    open: &[TxnRow],
) -> Vec<Finding> {
    let mut out = vec![];
    let cwd = ctx.cwd();
    let write_calls = |file: &str| uniq(accesses.iter().filter(|a| a.path == file && a.mode == "write").map(|a| a.call_id));
    for (u, u_wt) in live_peers(open, txn) {
        let Some(u_tip) = workspaces::head(&u_wt) else { continue };
        let Some(u_base) = ws_base(&cwd, x, &u_wt, &u_tip) else { continue };
        let u_writes: HashSet<String> = ws_changed(&u_wt, &u_base).into_iter().collect();
        let same_base = u_base == b;
        let who = peer_name(u);
        let other = || txn_other(u.id, Some(u.locator()));

        let mut files: Vec<String> = write_set.iter().filter(|f| u_writes.contains(*f) && !ww_files.contains(*f)).cloned().collect();
        sort_js(&mut files);
        for file in &files {
            if same_base {
                let mine_h = workspace_hunks(&txn.workspace, b, file);
                let theirs_h = workspace_hunks(&u_wt, &u_base, file);
                let ov = hunk_overlap(&mine_h, &theirs_h);
                let overlapping = !ov.mine.is_empty();
                let adds = if overlapping && ww != "lines" {
                    additions_of(file, &mine_h, &theirs_h, show_at(&cwd, b, file), read_workspace(&txn.workspace, file), read_workspace(&u_wt, file))
                } else {
                    None
                };
                if let Some(adds) = adds {
                    out.push(additions_finding(
                        txn.id,
                        file,
                        &ov,
                        &adds,
                        other(),
                        write_calls(file),
                        true,
                        &format!("you and {who} (uncommitted) both added new definitions at the same place"),
                    ));
                    continue;
                }
                let message = if overlapping {
                    format!(
                        "{file}: {who} is also changing {} (uncommitted); you changed {} — whoever integrates second will conflict",
                        fmt_range(span(&ov.theirs)),
                        fmt_range(span(&ov.mine))
                    )
                } else {
                    format!("{file}: {who} is also changing this file (uncommitted), in other lines")
                };
                out.push(finding(
                    "ww",
                    if overlapping { Severity::High } else { Severity::Low },
                    txn.id,
                    file,
                    span(&ov.mine),
                    span(&ov.theirs),
                    "lines",
                    true,
                    other(),
                    write_calls(file),
                    message,
                ));
            } else {
                out.push(finding(
                    "ww",
                    Severity::Medium,
                    txn.id,
                    file,
                    None,
                    None,
                    "file",
                    true,
                    other(),
                    write_calls(file),
                    format!("{file}: {who} is also changing this file (uncommitted, from a different snapshot base)"),
                ));
            }
        }

        // T read a file that U is changing (and T doesn't write it).
        let mut read_files: Vec<String> =
            accesses.iter().filter(|a| a.mode == "read" && u_writes.contains(&a.path) && !write_set.contains(&a.path)).map(|a| a.path.clone()).collect::<IndexSet<_>>().into_iter().collect();
        sort_js(&mut read_files);
        for file in &read_files {
            let reads: Vec<&FileAccess> = accesses.iter().filter(|a| a.mode == "read" && &a.path == file).collect();
            let base_blob = blob_at(&cwd, b, file);
            let (mut mine, mut theirs) = (vec![], vec![]);
            let mut precision = "file";
            if same_base {
                let uh = workspace_hunks(&u_wt, &u_base, file);
                for r in &reads {
                    let (Some(ls), Some(le)) = (r.line_start, r.line_end) else { continue };
                    if r.version_before != base_blob {
                        continue;
                    }
                    precision = "lines";
                    let hit = read_touches((ls, le), &uh);
                    if !hit.is_empty() {
                        mine.push((ls, le));
                        theirs.extend(hit);
                    }
                }
                if precision == "lines" && mine.is_empty() {
                    continue; // U changes lines T never read
                }
            }
            let message = if !mine.is_empty() {
                format!("{file}: you read {}; {who} is changing {} (uncommitted)", fmt_range(span(&mine)), fmt_range(span(&theirs)))
            } else {
                format!("{file}: you read this file; {who} is changing it (uncommitted)")
            };
            out.push(finding(
                "stale_read",
                if mine.is_empty() { Severity::Low } else { Severity::Medium },
                txn.id,
                file,
                span(&mine),
                span(&theirs),
                precision,
                true,
                other(),
                uniq(reads.iter().map(|r| r.call_id)),
                message,
            ));
        }
    }
    out
}

fn additions_of(file: &str, mine: &[Hunk], theirs: &[Hunk], base: Option<String>, mine_text: Option<String>, theirs_text: Option<String>) -> Option<ConcurrentAdditions> {
    let (base, mine_text, theirs_text) = (base?, mine_text?, theirs_text?);
    concurrent_additions(file, mine, theirs, &base, &mine_text, &theirs_text)
}

/// Overlapping lines that are only concurrent additions of distinct new definitions (policy `landing.ww: "symbol"`).
#[allow(clippy::too_many_arguments)]
fn additions_finding(txn_id: i64, file: &str, ov: &Overlap, adds: &ConcurrentAdditions, other: Option<Other>, call_ids: Vec<i64>, live: bool, lead: &str) -> Finding {
    let mut f = finding(
        "ww",
        Severity::Low,
        txn_id,
        file,
        span(&ov.mine),
        span(&ov.theirs),
        "symbol",
        live,
        other,
        call_ids,
        format!("{file}: {lead} (yours: {}; theirs: {}) — different names, so mascc land keeps both", adds.mine.join(", "), adds.theirs.join(", ")),
    );
    f.symbols = Some(adds.mine.iter().chain(adds.theirs.iter()).map(|n| format!("{n} (new)")).collect());
    f
}

/// A symbol-aware judgement of a committed stale read.
#[derive(Debug, Clone)]
pub struct SymbolStale {
    pub severity: Severity,
    pub mine: Vec<Range>,
    pub theirs: Vec<Range>,
    pub symbols: Vec<String>,
    pub why: String,
    pub used_signature: bool,
}

fn is_signature_label(label: &str) -> bool {
    // /[(+]signature[+)]/
    ["(signature)", "(signature+", "+signature)", "+signature+"].iter().any(|p| label.contains(p))
}

/// The work's changed lines (its write set in its workspace, against the base `b`): (path, line, text).
pub type OwnLines = Vec<(String, i64, String)>;

pub fn own_changed_lines(repo_cwd: &str, b: &str, wt: &Workspace, write_set: &[String]) -> OwnLines {
    let mut out = vec![];
    for f in write_set {
        let Some(content) = read_workspace(wt, f) else { continue };
        let lines: Vec<&str> = content.split('\n').collect();
        let ranges: Vec<Range> = if show_at(repo_cwd, b, f).is_none() {
            vec![(1, lines.len() as i64)]
        } else {
            workspace_hunks(wt, b, f).into_iter().filter(|h| h.new.1 >= h.new.0).map(|h| h.new).collect()
        };
        for (a, z) in ranges {
            for l in a..=z {
                if let Some(t) = lines.get((l - 1) as usize).filter(|t| !t.trim().is_empty()) {
                    out.push((f.clone(), l, t.to_string()));
                }
            }
        }
    }
    out
}

/// The text rule (a file without a parser; spec/findings.md "Stale reads of other text files"): the
/// names the change `before → after` of `file` removes or renames that the work's changed lines refer to (and to no
/// definition the file still has), as (name, path, line). Only names the file defines count (a heading's anchor, a
/// key, a definition in code by its shape: `fn x`, `def x`, `class X`, …): a word of the work that the file only uses
/// (a crate path like `mascc_stig_lang`, a method like `as_str`) is not a use of the file. A stale read of a Markdown or
/// settings file blocks only when this is not empty; of code without a parser, never (it warns).
pub fn text_dependence(file: &str, before: &str, after: &str, own: &OwnLines) -> Vec<(String, String, i64)> {
    broken_refs(file, before, after, own.iter().map(|(p, _, t)| (p.as_str(), t.as_str())), false).into_iter().map(|(i, n)| (n.text, own[i].0.clone(), own[i].1)).collect()
}

/// "`#a` (docs/x.md:3), `b.c` (y.md:7)": the names of a text dependence and the first line that refers to each.
fn dependence_list(dep: &[(String, String, i64)]) -> String {
    let mut seen: Vec<&str> = vec![];
    let mut parts = vec![];
    for (n, p, l) in dep {
        if seen.contains(&n.as_str()) {
            continue;
        }
        seen.push(n);
        parts.push(format!("`{n}` ({p}:{l})"));
    }
    let more = if parts.len() > 3 { format!(" and {} more", parts.len() - 3) } else { String::new() };
    format!("{}{more}", parts.into_iter().take(3).collect::<Vec<_>>().join(", "))
}

/// A stale read of a file without a parser, judged by the text rule: high when the work's changed lines refer to a name
/// the target's change removed or renamed, in a Markdown, settings or plain-text file; medium for the same in code of a
/// language without a parser (Rust, Go, Java, …: names alone never block code, spec/findings.md); else medium when the
/// read held changed lines (or could not be compared), low when it did not. (severity, why: appended to the message.)
fn text_stale(file: &str, dep: &[(String, String, i64)], touched: bool, has_writes: bool, target: &str) -> (Severity, String) {
    if !dep.is_empty() && has_writes {
        if names_never_block(file) {
            (Severity::Medium, format!(" — your change refers to {}, which {target} removed or renamed; mascc has no parser for this language, so it does not block: check those lines", dependence_list(dep)))
        } else {
            (Severity::High, format!(" — your change refers to {}, which {target} removed or renamed", dependence_list(dep)))
        }
    } else if touched {
        (Severity::Medium, " — your change does not refer to a name that changed (it can land; check the text)".to_string())
    } else {
        (Severity::Low, String::new())
    }
}

/// Code in a language without a parser: its names are found by shape, never precisely enough to block a landing.
pub fn names_never_block(file: &str) -> bool {
    lang_for(file).is_none() && mascc_stig_lang::names::file_kind(file) == mascc_stig_lang::names::FileKind::Code
}

/// The names of a text dependence, for a finding's `symbols`.
fn dependence_names(dep: &[(String, String, i64)]) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for (n, _, _) in dep {
        if !out.contains(n) {
            out.push(n.clone());
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Symbol-aware severity for a committed stale read (policy `landing.stale_reads: "symbol"`):
///   high   T's changed lines reference a changed symbol by name, or T modified it;
///   medium T read the changed symbol's lines (a ranged read), but its changes don't use it;
///   low    the change is only in symbols T neither uses nor modified.
/// None (fall back to line-level judgement) when the language has no parser, or a changed line lies outside every
/// definition.
#[allow(clippy::too_many_arguments)]
fn symbol_stale_read(
    file: &str, theirs: &[Hunk], reads: &[&FileAccess], own: &OwnFootprint, has_writes: bool, before: Option<&str>, after: Option<&str>, strict: bool,
) -> Option<SymbolStale> {
    let lang = lang_for(file)?;
    if !symbols_ready() || theirs.is_empty() {
        return None;
    }
    let (before, after) = (before?, after?);
    let mut per_hunk = vec![];
    for h in theirs {
        let syms = hunk_symbols(h, before, after, lang)?;
        if syms.is_empty() {
            return None;
        }
        per_hunk.push((h, syms));
    }
    // Targeted reads only: a Read of the whole file shows no interest in any one symbol.
    let n = before.split('\n').count() as i64 - if before.ends_with('\n') { 1 } else { 0 };
    let ranged: Vec<Range> = reads
        .iter()
        .filter_map(|r| match (r.line_start, r.line_end) {
            (Some(s), Some(e)) if !(s <= 1 && e >= n) => Some((s, e)),
            _ => None,
        })
        .collect();

    let (mut used, mut read): (Vec<usize>, Vec<usize>) = (vec![], vec![]);
    let (mut used_names, mut read_names): (IndexSet<String>, IndexSet<String>) = (IndexSet::new(), IndexSet::new());
    let mut used_signature = false;
    let mut body_only = true;
    let mut mine_read: Vec<Range> = vec![];
    for (i, (h, syms)) in per_hunk.iter().enumerate() {
        let dep: Vec<_> = syms
            .iter()
            .filter(|s| own.refs.resolves(file, &s.qualname, &[Some(before), Some(after)]) == Resolution::Yes || own.modified.contains(&format!("{file}:{}", s.qualname)))
            .collect();
        if !dep.is_empty() && has_writes {
            used.push(i);
            for s in &dep {
                used_names.insert(s.qualname.clone());
            }
            if dep.iter().any(|s| is_signature_label(&s.label)) {
                used_signature = true;
            }
            if dep.iter().any(|s| !s.label.ends_with("(body)") || own.modified.contains(&format!("{file}:{}", s.qualname))) {
                body_only = false;
            }
        }
        for s in syms {
            let hit: Vec<Range> = ranged.iter().copied().filter(|r| touches(*r, s.base_range.unwrap_or(h.old))).collect();
            if hit.is_empty() {
                continue;
            }
            read.push(i);
            read_names.insert(s.qualname.clone());
            mine_read.extend(hit);
        }
    }
    let labels = |ps: &[usize]| -> Vec<String> {
        let mut set = IndexSet::new();
        for &i in ps {
            for s in &per_hunk[i].1 {
                set.insert(s.label.clone());
            }
        }
        set.into_iter().collect()
    };
    let list = |names: &IndexSet<String>| names.iter().cloned().collect::<Vec<_>>().join(", ");
    if !used.is_empty() {
        let severity = if body_only && !strict { Severity::Medium } else { Severity::High };
        let why = if severity == Severity::Medium {
            format!("your change uses {}, whose body changed (its interface didn't: behaviour is for the checks)", list(&used_names))
        } else {
            format!("your change uses {}", list(&used_names))
        };
        return Some(SymbolStale { severity, mine: mine_read, theirs: used.iter().map(|&i| per_hunk[i].0.old).collect(), symbols: labels(&used), why, used_signature });
    }
    if !read.is_empty() {
        return Some(SymbolStale {
            severity: Severity::Medium,
            mine: mine_read,
            theirs: read.iter().map(|&i| per_hunk[i].0.old).collect(),
            symbols: labels(&read),
            why: format!("you read {}, but your change doesn't use {}", list(&read_names), if read_names.len() == 1 { "it" } else { "them" }),
            used_signature,
        });
    }
    let mut all = IndexSet::new();
    for (_, syms) in &per_hunk {
        for s in syms {
            all.insert(s.qualname.clone());
        }
    }
    let every: Vec<usize> = (0..per_hunk.len()).collect();
    Some(SymbolStale {
        severity: Severity::Low,
        mine: vec![],
        theirs: theirs.iter().map(|h| h.old).collect(),
        symbols: labels(&every),
        why: format!("only in {}, which your change doesn't use", list(&all)),
        used_signature,
    })
}

/// For reads of versions other than the snapshot base: the first such version whose diff to the target changes the
/// signature of a symbol T's own changes use.
#[allow(clippy::too_many_arguments)]
fn used_since_read(
    file: &str, reads: &[&FileAccess], target_blob: Option<&str>, x: &str, own: &OwnFootprint, has_writes: bool, repo_cwd: &str, informed: &Informed,
) -> Option<SymbolStale> {
    let stale_version = reads.iter().find_map(|r| r.version_before.as_deref().filter(|v| Some(*v) != target_blob));
    let target_blob = target_blob?;
    if reads.iter().any(|r| r.version_before.as_deref() == Some(target_blob) && informed(file, stale_version, target_blob, r.ts)) {
        return None;
    }
    let after = show_at(repo_cwd, x, file);
    let versions: IndexSet<&str> = reads.iter().filter_map(|r| r.version_before.as_deref()).filter(|v| *v != target_blob).collect();
    for v in versions {
        let hunks = blob_hunks(repo_cwd, v, target_blob);
        let seen = mascc_stig_git::batch::blob(repo_cwd, v);
        let (Some(hunks), Some(seen)) = (hunks, seen) else { continue };
        let r = symbol_stale_read(file, &hunks, &[], own, has_writes, Some(&seen), after.as_deref(), false);
        if let Some(r) = r.filter(|r| r.used_signature) {
            return Some(r);
        }
    }
    None
}

/// Per-read validation (policy `landing.reads: "read-committed"`).
#[allow(clippy::too_many_arguments)]
fn per_read_findings(
    repo_cwd: &str, b: &str, x: &str, opts: &SiOptions, accesses: &[FileAccess], ww_files: &HashSet<String>, has_writes: bool,
    own: &dyn Fn() -> std::rc::Rc<OwnFootprint>, own_lines: &dyn Fn() -> std::rc::Rc<OwnLines>, txn_id: i64, informed: &Informed,
) -> Vec<Finding> {
    let mut out = vec![];
    let base_of: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    let read_base = |r: &FileAccess| -> String {
        let Some(h) = &r.head else { return b.to_string() };
        base_of.borrow_mut().entry(h.clone()).or_insert_with(|| merge_base(repo_cwd, x, h).unwrap_or_else(|| b.to_string())).clone()
    };
    let mut by_file: IndexMap<String, Vec<&FileAccess>> = IndexMap::new();
    for a in accesses {
        if a.mode != "read" || ww_files.contains(&a.path) {
            continue;
        }
        by_file.entry(a.path.clone()).or_default().push(a);
    }
    let mut files: Vec<(String, Vec<&FileAccess>)> = by_file.into_iter().collect();
    files.sort_by(|a, b| locale_compare(&a.0, &b.0));
    for (file, reads) in &files {
        let file = file.as_str();
        let target_blob = blob_at(repo_cwd, x, file);
        let current = |r: &FileAccess| {
            let rb = read_base(r);
            rb == x || blob_at(repo_cwd, &rb, file) == target_blob
        };
        let stale: Vec<&FileAccess> = reads
            .iter()
            .copied()
            .filter(|r| {
                !current(r)
                    && !reads.iter().any(|r2| {
                        r2.access_id > r.access_id
                            && current(r2)
                            && target_blob.as_ref().is_some_and(|tb| informed(file, blob_at(repo_cwd, &read_base(r), file).as_deref(), tb, r2.ts))
                    })
            })
            .collect();
        if stale.is_empty() {
            continue;
        }
        let mut groups: IndexMap<String, Vec<&FileAccess>> = IndexMap::new();
        for r in &stale {
            groups.entry(read_base(r)).or_default().push(r);
        }
        let mut best: Option<Finding> = None;
        for (base, rs) in &groups {
            let theirs = diff_hunks(repo_cwd, base, x, file);
            if theirs.is_empty() {
                continue;
            }
            let theirs_old: Vec<Range> = theirs.iter().map(|h| h.old).collect();
            let commits = commits_touching(repo_cwd, base, x, file);
            let clist = commit_list(&commits);
            let base_blob = blob_at(repo_cwd, base, file);
            let at_base: Vec<&FileAccess> = rs.iter().copied().filter(|r| r.version_before.is_some() && r.version_before == base_blob).collect();
            let since = if base == b { "at your snapshot".to_string() } else { format!("at {} (before a sync)", short(base)) };
            let call_ids = uniq(rs.iter().map(|r| r.call_id));
            let sym = if opts.stale_reads != "lines" {
                symbol_stale_read(file, &theirs, &at_base, &own(), has_writes, show_at(repo_cwd, base, file).as_deref(), show_at(repo_cwd, x, file).as_deref(), opts.stale_reads == "symbol-strict")
            } else {
                None
            };
            let f = if let Some(sym) = sym {
                let mut f = finding(
                    "stale_read",
                    sym.severity,
                    txn_id,
                    file,
                    span(&sym.mine),
                    span(&sym.theirs),
                    "symbol",
                    false,
                    commits_other(commits.clone()),
                    call_ids,
                    format!("{file}: you read it {since}; {} has since changed {} ({clist}) — {}", opts.target, fmt_range(span(&sym.theirs)), sym.why),
                );
                f.symbols = Some(sym.symbols);
                f
            } else {
                let (mut mine, mut hit) = (vec![], vec![]);
                let mut whole = false;
                for r in &at_base {
                    match (r.line_start, r.line_end) {
                        (Some(s), Some(e)) => {
                            let h = read_touches((s, e), &theirs);
                            if !h.is_empty() {
                                mine.push((s, e));
                                hit.extend(h);
                            }
                        }
                        _ => whole = true,
                    }
                }
                let touched = !mine.is_empty() || whole;
                let comparable = !at_base.is_empty();
                // A file without a parser: the text rule (names), not the lines alone.
                let text = (lang_for(file).is_none() && opts.stale_reads != "lines").then(|| {
                    let dep = match (show_at(repo_cwd, base, file), show_at(repo_cwd, x, file)) {
                        (Some(bt), Some(xt)) => text_dependence(file, &bt, &xt, &own_lines()),
                        (Some(bt), None) => text_dependence(file, &bt, "", &own_lines()),
                        _ => vec![],
                    };
                    let (sev, why) = text_stale(file, &dep, touched || !comparable, has_writes, &opts.target);
                    (sev, why, if has_writes { dependence_names(&dep) } else { None })
                });
                let severity = if let Some((sev, _, _)) = &text {
                    *sev
                } else if !comparable {
                    Severity::Medium
                } else if touched {
                    if has_writes {
                        Severity::High
                    } else {
                        Severity::Medium
                    }
                } else {
                    Severity::Low
                };
                let their_span = span(if hit.is_empty() { &theirs_old } else { &hit });
                let why = text.as_ref().map(|(_, w, _)| w.as_str()).unwrap_or("");
                let message = if touched || !comparable {
                    format!(
                        "{file}: you read {} {since}; {} has since changed {} ({clist}){why}",
                        if comparable { fmt_range(span(&mine)) } else { "it".into() },
                        opts.target,
                        fmt_range(their_span)
                    )
                } else {
                    format!("{file}: {} changed {} ({clist}) since you read it {since}, outside the lines you read", opts.target, fmt_range(their_span))
                };
                let mut f = finding(
                    "stale_read",
                    severity,
                    txn_id,
                    file,
                    span(&mine),
                    their_span,
                    if text.is_some() { "names" } else if comparable && !mine.is_empty() { "lines" } else { "file" },
                    false,
                    commits_other(commits.clone()),
                    call_ids,
                    message,
                );
                if let Some((_, _, names)) = text {
                    f.symbols = names;
                }
                f
            };
            if best.as_ref().is_none_or(|bf| f.severity.rank() > bf.severity.rank()) {
                best = Some(f);
            }
        }
        if let Some(bf) = best {
            out.push(bf);
        }
    }
    out
}

/// T's changed lines (new side) in each file of its write set, with the file's text: what a dirty read judges.
pub fn work_lines(repo_cwd: &str, b: &str, wt: &Workspace, write_set: &[String]) -> Vec<OwnedWork> {
    let mut out = vec![];
    for file in write_set {
        if lang_for(file).is_none() {
            continue;
        }
        let Some(content) = read_workspace(wt, file) else { continue };
        let ranges: Vec<Range> = if show_at(repo_cwd, b, file).is_none() {
            vec![(1, (content.split('\n').count() as i64).max(1))]
        } else {
            workspace_hunks(wt, b, file).into_iter().filter(|h| h.new.1 >= h.new.0).map(|h| h.new).collect()
        };
        let mut lines = HashSet::new();
        for (a, z) in ranges {
            for l in a..=z {
                lines.insert(l as usize);
            }
        }
        if !lines.is_empty() {
            out.push(OwnedWork { path: file.clone(), content, lines });
        }
    }
    out
}

/// Delivered notices as reads (policy `landing.reads: "read-committed"`): dirty reads of a peer's signature changes.
fn notice_read_findings(
    db: &Db, txn: &TxnRow, repo_cwd: &str, x: &str, own: &dyn Fn() -> std::rc::Rc<OwnFootprint>, has_writes: bool,
    work: &dyn Fn() -> std::rc::Rc<Vec<OwnedWork>>,
) -> Result<Vec<Finding>> {
    if !has_writes || !symbols_ready() {
        return Ok(vec![]);
    }
    let rows: Vec<(i64, String)> = {
        let mut st = db.conn().prepare_cached(
            "SELECT DISTINCT source_txn AS sourceTxn, path FROM notification
       WHERE recipient_txn = ? AND delivered_at IS NOT NULL AND coalesce_key LIKE 'live:%' AND source_txn IS NOT NULL AND source_txn != ? AND path IS NOT NULL",
        )?;
        let r = st.query_map(params![txn.id, txn.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        r.collect::<std::result::Result<_, _>>()?
    };
    let calls_of = |u: i64, file: &str| -> Result<Vec<i64>> {
        let mut st = db.conn().prepare_cached(
            "SELECT DISTINCT delivered_call AS c FROM notification WHERE recipient_txn = ? AND source_txn = ? AND path = ? AND delivered_call IS NOT NULL AND coalesce_key LIKE 'live:%'",
        )?;
        let r = st.query_map(params![txn.id, u, file], |r| r.get(0))?;
        Ok(r.collect::<std::result::Result<_, _>>()?)
    };
    let mut out = vec![];
    for (source_txn, file) in rows {
        let Some(u) = db.get_txn(source_txn)? else { continue };
        let change = txn_change(db, repo_cwd, &u, x)?;
        let Some(lang) = lang_for(&file) else { continue };
        let Some(change) = change else {
            if u.status == "aborted" {
                out.push(finding(
                    "dirty_read",
                    Severity::Medium,
                    txn.id,
                    &file,
                    None,
                    None,
                    "file",
                    false,
                    txn_other(u.id, None),
                    calls_of(u.id, &file)?,
                    format!("{file}: you were told about txn #{}'s uncommitted change to this file, which was abandoned; check your change doesn't rely on it", u.id),
                ));
            }
            continue;
        };
        if change.landed_in {
            continue; // the target has U's change: the notice is now true there
        }
        let sigs = changed_signatures(repo_cwd, &change.from, std::slice::from_ref(&file), &change.to);
        let target_text = show_at(repo_cwd, x, &file);
        let target_syms: HashMap<String, String> =
            extract_symbols(target_text.as_deref().unwrap_or(""), lang).into_iter().map(|s| (s.qualname, s.signature_text)).collect();
        let fp = own();
        let until: i64 = db
            .conn()
            .query_row(
                "SELECT MAX(delivered_rev) AS t FROM notification WHERE recipient_txn = ? AND source_txn = ? AND path = ? AND delivered_at IS NOT NULL AND coalesce_key LIKE 'live:%'",
                params![txn.id, u.id, file],
                |r| r.get::<_, Option<i64>>(0),
            )?
            .unwrap_or(0);
        let sender_content = match &change.to {
            To::Commit(c) => show_at(repo_cwd, c, &file),
            To::Workspace(w) => read_workspace(w, &file),
        };
        let peer = |c: &ChangedSignature| -> Resolution {
            let judged = if c.qualname.contains('.') {
                None
            } else {
                peer_form(&file, target_text.as_deref(), sender_content.as_deref(), &c.name, &work(), false)
            };
            match judged {
                None => fp.refs.resolves(&file, &c.qualname, &[target_text.as_deref(), sender_content.as_deref()]),
                Some(true) => Resolution::Yes,
                Some(false) => Resolution::No,
            }
        };
        let mut judged = vec![];
        for c in &sigs {
            if fp.modified.contains(&format!("{file}:{}", c.qualname)) {
                continue;
            }
            if target_syms.get(&c.qualname) == c.after.as_ref() {
                continue;
            }
            if !signature_written_by(db, u.id, &file, &c.qualname, sender_content.as_deref(), until)? {
                continue;
            }
            judged.push((c, peer(c)));
        }
        let used: Vec<String> = judged.iter().filter(|(_, h)| *h == Resolution::Yes).map(|(c, _)| c.qualname.clone()).collect();
        let maybe: Vec<String> = judged.iter().filter(|(_, h)| *h == Resolution::Maybe).map(|(c, _)| c.qualname.clone()).collect();
        if used.is_empty() {
            if !maybe.is_empty() {
                let mut f = finding(
                    "dirty_read",
                    Severity::Low,
                    txn.id,
                    &file,
                    None,
                    None,
                    "symbol",
                    false,
                    txn_other(u.id, Some(u.locator())),
                    calls_of(u.id, &file)?,
                    format!(
                        "{file}: you were told about txn #{}'s change to the signature of {}; your change may use {} (mascc can't resolve what the name refers to there): check it against the target's {}",
                        u.id,
                        maybe.join(", "),
                        if maybe.len() == 1 { "it" } else { "them" },
                        maybe.join(", ")
                    ),
                );
                f.symbols = Some(maybe.iter().map(|n| format!("{n} (signature)")).collect());
                out.push(f);
            }
            continue;
        }
        let state = match u.status.as_str() {
            "aborted" => "was abandoned",
            "committed" => "landed elsewhere",
            _ => "is still uncommitted",
        };
        let names = used.join(", ");
        let tail = if u.status == "open" {
            format!("land after txn #{}, or check your change against the target's {names}", u.id)
        } else {
            format!("check your change against the target's {names}")
        };
        let mut f = finding(
            "dirty_read",
            Severity::High,
            txn.id,
            &file,
            None,
            None,
            "symbol",
            false,
            txn_other(u.id, Some(u.locator())),
            calls_of(u.id, &file)?,
            format!(
                "{file}: you were told about txn #{}'s change to the signature of {names}, which {state} and isn't on the target; your change uses {}, so it may rest on a version the target doesn't have — {tail}",
                u.id,
                if used.len() == 1 { "it" } else { "them" }
            ),
        );
        f.symbols = Some(used.iter().map(|n| format!("{n} (signature)")).collect());
        out.push(f);
    }
    Ok(out)
}

/// What a transaction changed: from a commit to a commit or to its workspace's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct TxnChange {
    pub from: String,
    pub to: To,
    /// The target already contains it (committed and integrated).
    pub landed_in: bool,
}

fn json_field(d: &str, key: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(d).ok()?.get(key)?.as_str().map(String::from)
}

/// What a transaction changed, from git: a landed candidate (`commit_rec`: target tip → candidate), the tip recorded
/// when it was committed, or, while it's open, its workspace against the merge-base with the target. None when none of
/// these is available.
pub fn txn_change(db: &Db, repo_cwd: &str, t: &TxnRow, x: &str) -> Result<Option<TxnChange>> {
    let landed: Option<(Option<String>, Option<String>)> = db
        .conn()
        .query_row(
            "SELECT target_tip AS targetTip, candidate FROM commit_rec WHERE txn_id = ? AND result = 'landed' ORDER BY id DESC LIMIT 1",
            params![t.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let in_x = |c: &str| git_maybe(repo_cwd, &["merge-base", "--is-ancestor", c, x]).is_some();
    if let Some((Some(tt), Some(cand))) = &landed {
        if has_object(repo_cwd, cand) {
            return Ok(Some(TxnChange { from: tt.clone(), to: To::Commit(cand.clone()), landed_in: in_x(cand) }));
        }
    }
    let from_tip = |tip: &str, target_tip: Option<&str>| -> Result<Option<TxnChange>> {
        let recorded_target = target_tip.filter(|t| has_object(repo_cwd, t)).unwrap_or(x);
        let mut from = merge_base(repo_cwd, recorded_target, tip);
        if from.as_deref() == Some(tip) {
            // Merged into the target: the change starts where the merge that brought it in found the target.
            let chain = git_maybe(repo_cwd, &["rev-list", "--first-parent", "--ancestry-path", &format!("{tip}..{recorded_target}")]).unwrap_or_default();
            let merge = chain.split('\n').rfind(|s| !s.is_empty()).map(String::from);
            let before = merge.and_then(|m| rev_parse(repo_cwd, &format!("{m}^1")));
            if let Some(before) = before {
                if git_maybe(repo_cwd, &["merge-base", "--is-ancestor", tip, &before]).is_none() {
                    if let Some(mb) = merge_base(repo_cwd, &before, tip).filter(|mb| mb != tip) {
                        return Ok(Some(TxnChange { from: mb, to: To::Commit(tip.into()), landed_in: in_x(tip) }));
                    }
                }
            }
        }
        if from.as_deref() == Some(tip) {
            // The recorded target already contains the tip: the change starts at the snapshot.
            let ev: Option<Option<String>> = db
                .conn()
                .query_row("SELECT detail_json AS d FROM txn_event WHERE txn_id = ? AND kind = 'refresh' ORDER BY id DESC LIMIT 1", params![t.id], |r| r.get(0))
                .optional()?;
            let snap = ev.flatten().and_then(|d| json_field(&d, "to")).or_else(|| t.base_commit.clone());
            if let Some(snap) = snap.filter(|s| has_object(repo_cwd, s)) {
                from = merge_base(repo_cwd, &snap, tip).or(from);
            }
        }
        Ok(from.map(|from| TxnChange { from, to: To::Commit(tip.into()), landed_in: in_x(tip) }))
    };
    // An open peer's change is its workspace's, read through its kind.
    let src = (t.status == "open").then(|| workspaces::content(&t.workspace)).flatten();
    let live = src.is_some();
    if !live {
        let ev: Option<Option<String>> = db
            .conn()
            .query_row("SELECT detail_json AS d FROM txn_event WHERE txn_id = ? AND kind IN ('commit', 'abort') ORDER BY id DESC LIMIT 1", params![t.id], |r| r.get(0))
            .optional()?;
        let d = ev.flatten().and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok());
        let tip = d.as_ref().and_then(|d| d.get("tip")).and_then(|v| v.as_str()).map(String::from);
        let target_tip = d.as_ref().and_then(|d| d.get("target_tip")).and_then(|v| v.as_str()).map(String::from);
        if let Some(tip) = tip.filter(|tip| has_object(repo_cwd, tip)) {
            return from_tip(&tip, target_tip.as_deref());
        }
        let reused: Option<i64> = db.conn().query_row("SELECT 1 FROM txn WHERE branch = ? AND id > ? LIMIT 1", params![t.branch, t.id], |r| r.get(0)).optional()?;
        let tip = match (&t.branch, reused) {
            (Some(br), None) => rev_parse(repo_cwd, &format!("refs/heads/{br}")),
            _ => None,
        };
        return match tip {
            Some(tip) => from_tip(&tip, None),
            None => Ok(None),
        };
    }
    // Its uncommitted change: its workspace's current state, through its kind.
    let Some(src) = src else { return Ok(None) };
    let from = src.head().and_then(|tip| src.base(x, Some(&tip)));
    Ok(from.map(|from| TxnChange { from, to: To::Workspace(t.workspace.clone()), landed_in: false }))
}

/// Delivered notices as reads of the version that landed (`landing.reads: "read-committed"`).
fn notice_reads(db: &Db, txn: &TxnRow, repo_cwd: &str, x: &str, informed: &Informed) -> Result<Vec<FileAccess>> {
    let rows: Vec<(i64, String, i64, i64)> = {
        let mut st = db.conn().prepare_cached(
            "SELECT source_txn AS u, path, delivered_rev AS at, delivered_call AS call FROM notification
       WHERE recipient_txn = ? AND delivered_at IS NOT NULL AND delivered_call IS NOT NULL AND source_txn IS NOT NULL AND source_txn != ?
         AND path IS NOT NULL AND coalesce_key LIKE 'live:%'
       ORDER BY delivered_rev",
        )?;
        let r = st.query_map(params![txn.id, txn.id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get(3)?)))?;
        r.collect::<std::result::Result<_, _>>()?
    };
    let mut out = vec![];
    let mut done: HashSet<String> = HashSet::new();
    for (u_id, path, at, call) in rows {
        let key = format!("{u_id}\t{path}");
        if done.contains(&key) {
            continue;
        }
        let Some(u) = db.get_txn(u_id)? else { continue };
        let Some(change) = txn_change(db, repo_cwd, &u, x)? else { continue };
        let To::Commit(commit) = &change.to else { continue };
        if !change.landed_in {
            continue;
        }
        let last_write: Option<i64> = db.conn().query_row(
            "SELECT MAX(COALESCE(c.rev_post, c.rev_pre)) AS ts FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id
         WHERE c.txn_id = ? AND a.mode = 'write' AND res.path = ?",
            params![u.id, path],
            |r| r.get(0),
        )?;
        match last_write {
            Some(lw) if lw <= at => {}
            _ => continue, // told about an earlier state than the one that landed
        }
        done.insert(key);
        let Some(blob) = blob_at(repo_cwd, commit, &path) else { continue };
        if !informed(&path, None, &blob, at) {
            continue;
        }
        let after: i64 = db
            .conn()
            .query_row("SELECT MAX(a.id) AS id FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND c.id <= ?", params![txn.id, call], |r| {
                r.get::<_, Option<i64>>(0)
            })?
            .unwrap_or(0);
        out.push(FileAccess {
            access_id: after as f64 + 0.5,
            call_id: call,
            mode: "read".into(),
            path,
            line_start: None,
            line_end: None,
            version_before: Some(blob),
            head: Some(commit.clone()),
            ts: at,
        });
    }
    Ok(out)
}

/// A move of a transaction's HEAD that brought the target's work in: a merge of the target, or a rebase onto it.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshPoint {
    pub head: String,
    pub base: String,
    pub from: String,
    pub call_id: i64,
    pub ts: i64,
    /// 'mascc' or 'agent'.
    pub origin: String,
}

/// The transaction's refreshes, oldest first, from the HEADs its calls were made at.
pub fn refresh_points(db: &Db, txn_id: i64, repo_cwd: &str, x: &str) -> Result<Vec<RefreshPoint>> {
    let calls: Vec<(i64, String, i64)> = {
        let mut st = db.conn().prepare_cached("SELECT id, head_commit AS head, rev_pre AS ts FROM call WHERE txn_id = ? AND head_commit IS NOT NULL AND rev_pre IS NOT NULL ORDER BY id")?;
        let r = st.query_map(params![txn_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        r.collect::<std::result::Result<_, _>>()?
    };
    let mut bases: HashMap<String, Option<String>> = HashMap::new();
    let by_mascc: HashSet<Option<String>> = {
        let mut st = db.conn().prepare_cached(
            "SELECT json_extract(detail_json, '$.head') AS head FROM txn_event WHERE txn_id = ? AND kind = 'refresh' AND json_extract(detail_json, '$.origin') = 'mascc'",
        )?;
        let r = st.query_map(params![txn_id], |r| r.get::<_, Option<String>>(0))?;
        r.collect::<std::result::Result<_, _>>()?
    };
    let mut out = vec![];
    let mut prev: Option<(String, Option<String>)> = None;
    for (id, head, ts) in calls {
        if prev.as_ref().is_some_and(|p| p.0 == head) {
            continue;
        }
        let base = bases.entry(head.clone()).or_insert_with(|| merge_base(repo_cwd, x, &head)).clone();
        if let Some((_, Some(pb))) = &prev {
            if let Some(bs) = &base {
                if bs != pb {
                    out.push(RefreshPoint {
                        head: head.clone(),
                        base: bs.clone(),
                        from: pb.clone(),
                        call_id: id,
                        ts,
                        origin: if by_mascc.contains(&Some(head.clone())) { "mascc".into() } else { "agent".into() },
                    });
                }
            }
        }
        prev = Some((head, base));
    }
    Ok(out)
}

/// Refreshes as reads (`landing.reads: "read-committed"`).
fn refresh_reads(db: &Db, txn: &TxnRow, repo_cwd: &str, x: &str, accesses: &[FileAccess]) -> Result<Vec<FileAccess>> {
    let read: IndexSet<&str> = accesses.iter().filter(|a| a.mode == "read").map(|a| a.path.as_str()).collect();
    if read.is_empty() {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for r in refresh_points(db, txn.id, repo_cwd, x)? {
        let before: i64 = db
            .conn()
            .query_row("SELECT MAX(a.id) AS id FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND c.id < ?", params![txn.id, r.call_id], |row| {
                row.get::<_, Option<i64>>(0)
            })?
            .unwrap_or(0);
        for file in &read {
            if blob_at(repo_cwd, &r.base, file) == blob_at(repo_cwd, &r.from, file) {
                continue;
            }
            out.push(FileAccess {
                access_id: before as f64 + 0.5,
                call_id: r.call_id,
                mode: "read".into(),
                path: file.to_string(),
                line_start: None,
                line_end: None,
                version_before: blob_at(repo_cwd, &r.head, file),
                head: Some(r.head.clone()),
                ts: r.ts,
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct WrittenLine {
    pub ts: i64,
    pub line: String,
    pub head: Option<String>,
}

/// The lines a transaction wrote, per file, with when; `opaque`: files it also wrote in ways whose text isn't known.
#[derive(Debug, Clone, Default)]
pub struct WrittenLines {
    pub lines: IndexMap<String, Vec<WrittenLine>>,
    pub opaque: IndexMap<String, Vec<i64>>,
}

impl WrittenLines {
    pub fn get(&self, file: &str) -> &[WrittenLine] {
        self.lines.get(file).map(Vec::as_slice).unwrap_or(&[])
    }
}

fn js_split_lines(s: &str) -> impl Iterator<Item = &str> {
    s.split('\n')
}

/// The lines a transaction wrote, per file, with when: an Edit's new text, a Write's changed lines, the whole lines a
/// write left (recorded by the hook).
pub fn written_lines_of(db: &Db, txn_id: i64) -> Result<WrittenLines> {
    let mut w = WrittenLines::default();
    let rows: Vec<(String, Option<String>, Option<i64>, Option<i64>, i64, Option<String>, Option<mascc_stig_store::rusqlite::types::Value>)> = {
        let mut st = db.conn().prepare_cached(
            "SELECT res.path AS path, c.input_json AS input, a.line_start AS ls, a.line_end AS le, COALESCE(c.rev_post, c.rev_pre) AS ts,
              c.head_commit AS head, json_extract(a.detail_json, '$.text') AS text
       FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id
       WHERE c.txn_id = ? AND a.mode = 'write' AND c.status = 'ok'",
        )?;
        let r = st.query_map(params![txn_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, Option<i64>>(4)?.unwrap_or(0), r.get(5)?, r.get(6)?)))?;
        r.collect::<std::result::Result<_, _>>()?
    };
    for (path, input, ls, le, ts, head, text) in rows {
        let input: serde_json::Value = input.and_then(|i| serde_json::from_str(&i).ok()).unwrap_or(serde_json::Value::Null);
        let input = if input.is_object() { input } else { serde_json::json!({}) };
        let mut lines: Vec<String> = vec![];
        let mut known = false;
        if let Some(s) = input.get("new_string").and_then(|v| v.as_str()) {
            known = true;
            lines.extend(js_split_lines(s).map(String::from));
        }
        if let Some(edits) = input.get("edits").and_then(|v| v.as_array()) {
            known = true;
            for e in edits {
                if let Some(s) = e.get("new_string").and_then(|v| v.as_str()) {
                    lines.extend(js_split_lines(s).map(String::from));
                }
            }
        }
        if let (Some(content), Some(ls), Some(le)) = (input.get("content").and_then(|v| v.as_str()), ls, le) {
            known = true;
            if le >= ls {
                let parts: Vec<&str> = content.split('\n').collect();
                let start = ((ls - 1).max(0) as usize).min(parts.len());
                let end = (le.max(0) as usize).min(parts.len());
                if start < end {
                    lines.extend(parts[start..end].iter().map(|s| s.to_string()));
                }
            }
        }
        if let Some(mascc_stig_store::rusqlite::types::Value::Text(t)) = &text {
            known = true;
            lines.extend(js_split_lines(t).map(String::from));
        }
        if !known {
            w.opaque.entry(path.clone()).or_default().push(ts);
        }
        let entry = w.lines.entry(path.clone()).or_default();
        for line in lines {
            let t = mascc_stig_lang::js::trim(&line);
            if !t.is_empty() {
                entry.push(WrittenLine { ts, line: t.to_string(), head: head.clone() });
            }
        }
    }
    Ok(w)
}

/// Had sender U already written the signature of `qualname` (as it stands in `sender_content`) by revision `until`?
/// True when it can't tell.
pub fn signature_written_by(db: &Db, sender: i64, file: &str, qualname: &str, sender_content: Option<&str>, until: i64) -> Result<bool> {
    let (Some(lang), Some(content)) = (lang_for(file), sender_content) else { return Ok(true) };
    let Some(sym) = extract_symbols(content, lang).into_iter().find(|x| x.qualname == qualname) else { return Ok(true) };
    if sym.signature[1] > sym.signature[0] {
        return Ok(true);
    }
    let header = mascc_stig_lang::js::trim(content.split('\n').nth(sym.signature[0].wrapping_sub(1)).unwrap_or("")).to_string();
    let w = written_lines_of(db, sender)?;
    if w.opaque.get(file).is_some_and(|v| v.iter().any(|ts| *ts <= until)) {
        return Ok(true);
    }
    Ok(w.get(file).iter().any(|x| x.ts <= until && x.line == header))
}

/// Could T's view of `file` at version `to`, gained at revision `at`, have informed its change, where T had earlier
/// seen version `from` (None: the snapshot base's)?
pub type Informed<'a> = Box<dyn Fn(&str, Option<&str>, &str, i64) -> bool + 'a>;

/// `text_rule`: a file without a parser is judged by the text rule (its names): a later view of its version `to` (a
/// read, or a merge that brought it in) informs the work unless the work's changed lines still refer to a name the
/// change `from → to` removed or renamed. Without it (`landing.stale_reads: "lines"`), such a view never informs.
fn informer<'a>(db: &'a Db, txn: &'a TxnRow, repo_cwd: &'a str, b: &'a str, wt: &'a Workspace, write_set: &'a [String], text_rule: bool) -> Informed<'a> {
    let content: RefCell<HashMap<String, Option<String>>> = RefCell::new(HashMap::new());
    let written: RefCell<Option<WrittenLines>> = RefCell::new(None);
    let own_text: RefCell<Option<OwnLines>> = RefCell::new(None);
    Box::new(move |file: &str, from: Option<&str>, to: &str, at: i64| -> bool {
        let blob_text = |bl: &str| content.borrow_mut().entry(bl.to_string()).or_insert_with(|| mascc_stig_git::batch::blob(repo_cwd, bl)).clone();
        let Some(lang) = lang_for(file) else {
            if !text_rule {
                return false;
            }
            let before = match from {
                Some(f) => blob_text(f),
                None => show_at(repo_cwd, b, file),
            };
            let (Some(before), Some(after)) = (before, blob_text(to)) else { return false };
            let mut own = own_text.borrow_mut();
            let own = own.get_or_insert_with(|| own_changed_lines(repo_cwd, b, wt, write_set));
            // Only when the work's lines no longer refer to a name the change removed or renamed. Unlike code, a line
            // written after the view does not rest on it: the view may be a warning of uncommitted work that the agent
            // rightly did not follow then (main still had the name), and the line still names what main no longer has
            // (in a recorded mixed-workload sweep with Claude, this let four broken landings through in one seed).
            return text_dependence(file, &before, &after, own).is_empty();
        };
        let before = match from {
            Some(f) => blob_text(f),
            None => show_at(repo_cwd, b, file),
        };
        let Some(after) = blob_text(to) else { return false };
        let changed: Vec<String> = match &before {
            None => extract_symbols(&after, lang).into_iter().map(|x| x.qualname).collect(),
            Some(bf) => signature_changes(bf, &after, lang).into_iter().map(|c| c.qualname).collect(),
        };
        if changed.is_empty() {
            return true;
        }
        if written.borrow().is_none() {
            *written.borrow_mut() = Some(written_lines_of(db, txn.id).unwrap_or_default());
        }
        let wl = written.borrow();
        let wl = wl.as_ref().unwrap();
        for f in write_set {
            if f == file {
                continue;
            }
            let Some(text) = read_workspace(wt, f) else { continue };
            let lines: Vec<&str> = text.split('\n').collect();
            let mine: Vec<Hunk> = workspace_hunks(wt, b, f).into_iter().filter(|h| h.new.1 >= h.new.0).collect();
            let late: HashSet<&str> = wl.get(f).iter().filter(|w| w.ts >= at).map(|w| w.line.as_str()).collect();
            let mut early: HashSet<usize> = HashSet::new();
            for h in &mine {
                for l in h.new.0..=h.new.1 {
                    let line = mascc_stig_lang::js::trim(lines.get((l - 1) as usize).copied().unwrap_or(""));
                    if !line.is_empty() && !late.contains(line) {
                        early.insert(l as usize);
                    }
                }
            }
            if early.is_empty() {
                continue;
            }
            let wt_owned = wt.clone();
            let mut refs = NameRefs::new(Some(Box::new(move |p: &str| read_workspace(&wt_owned, p))));
            refs.add(f, &text, Lines::Set(&early), AddOpts::default());
            if changed.iter().any(|q| refs.resolves(file, q, &[before.as_deref(), Some(&after)]) != Resolution::No) {
                return false;
            }
        }
        true
    })
}

/// Signature text of `qualname` in a blob (None when absent or unparseable).
fn signature_in(repo_cwd: &str, blob: &str, file: &str, qualname: &str) -> Option<String> {
    let lang = lang_for(file)?;
    let content = mascc_stig_git::batch::blob(repo_cwd, blob)?;
    extract_symbols(&content, lang).into_iter().find(|s| s.qualname == qualname).map(|s| s.signature_text)
}
