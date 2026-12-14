//! Turn `mascc check` findings and landings of previously warned-about live changes into notifications.
//! Used by `mascc check --warn`, which the optional git hooks run after merges, rebases and
//! commits.

use std::cell::OnceCell;
use std::collections::HashSet;

use mascc_stig_core::agent::agent_word;
use mascc_stig_core::{Finding, NewNotification, NotificationRow, Severity};
use mascc_stig_git::git::git_maybe;
use mascc_stig_git::hash::sha1_hex;
use mascc_stig_lang::livesymbols::{symbol_diff, ChangeFacet};
use mascc_stig_lang::parse::lang_for;
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs, Resolution};
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::{FromRow, Store};
use serde_json::{json, Value};

use crate::check::TxnReport;
use crate::refresh::{pending_sentence, refresh_blocked, RefreshMode};
use crate::si::{blob_at, txn_change, work_lines, OwnedWork};
use crate::symbolic::{read_workspace, To};
use crate::{Db, Result};

mod access;

/// Finding kinds worth interrupting an agent for. `opaque` is never queued.
pub const NOTIFY_KINDS: &[&str] = &["ww", "stale_read", "write_skew", "dirty_read", "read_version_mismatch", "phantom", "isolation_violation"];

/// write_skew in the outgoing direction: this change breaks calls already on the target (the second lander).
pub fn is_outgoing(f: &Finding) -> bool {
    f.kind == "write_skew" && f.direction.as_deref() == Some("outgoing")
}

const MAX_MESSAGE: usize = 300;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NotifyResult {
    pub queued: i64,
    pub duplicates: i64,
    pub undeliverable: i64,
    pub recipients: Vec<String>,
}

fn sev_rank(s: Severity) -> u8 {
    3 - s.rank()
}

pub fn at_least(s: Severity, min: Severity) -> bool {
    sev_rank(s) <= sev_rank(min)
}

pub fn is_severity(s: &str) -> bool {
    Severity::parse(s).is_some()
}

/// Live top-level sessions that worked in the transaction. A subagent's calls make its parent a recipient
/// (mascc-stig-store's).
pub fn txn_recipients(db: &Db, txn_id: i64) -> Result<Vec<String>> {
    Ok(mascc_stig_store::lease::txn_recipients(db, txn_id)?)
}

/// Options of `enqueue_finding_notifications`.
pub struct NotifyOpts<'a> {
    pub min_severity: Severity,
    pub now: i64,
    pub repo_cwd: Option<&'a str>,
    pub refresh_mode: Option<&'a dyn Fn(&str) -> RefreshMode>,
    /// The workspace's policy has `warn.relevance: lines`: a landing's warning also sums up the changes the work only
    /// read (by workspace locator; None: symbol).
    pub relevance_lines: Option<&'a dyn Fn(&str) -> bool>,
}

pub fn enqueue_finding_notifications(db: &Db, report: &TxnReport, opts: &NotifyOpts) -> Result<NotifyResult> {
    let mut out = NotifyResult::default();
    let wt = report.txn.locator();
    let mode = opts.refresh_mode.map(|f| f(wt));
    let refreshes = mode == Some(RefreshMode::Auto) && refresh_blocked(db, RefreshMode::Auto, &report.txn.workspace, Some(&report.target), None, opts.now)?.is_none();
    let findings: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|f| NOTIFY_KINDS.contains(&f.kind.as_str()) && at_least(f.severity, opts.min_severity) && !covered_reverse(f, &report.findings))
        .collect();
    let held = |f: &Finding| {
        refreshes
            && !f.live
            && f.other.as_ref().and_then(|o| o.commits.as_ref()).is_some_and(|c| !c.is_empty())
            && matches!(f.kind.as_str(), "ww" | "stale_read" | "write_skew")
    };
    let recipients = txn_recipients(db, report.txn.id)?;
    let mut got: Vec<String> = vec![];
    if let Some(cwd) = opts.repo_cwd {
        let lines = opts.relevance_lines.is_some_and(|f| f(wt));
        enqueue_landed_notices(db, report, cwd, &recipients, opts.now, &mut out, &mut got, mode.unwrap_or(RefreshMode::Advise), refreshes, lines)?;
    }
    // Accesses to another workspace: one warning per (session, workspace), not per file (notify/access.rs).
    let mut access = access::Groups::new();
    for f in findings {
        let to = finding_recipients(db, f, &recipients)?;
        if to.is_empty() {
            out.undeliverable += 1;
            continue;
        }
        if is_access_finding(f) {
            for r in &to {
                access.add(r, f);
            }
            continue;
        }
        for r in &to {
            let mut detail = f.to_json();
            if held(f) {
                detail.as_object_mut().unwrap().insert("hold".into(), json!("refresh"));
            }
            let inserted = db.enqueue_notification(&NewNotification {
                recipient_session: r.clone(),
                recipient_txn: Some(report.txn.id),
                source_session: f.other.as_ref().and_then(|o| o.session_id.clone()),
                source_txn: f.other.as_ref().and_then(|o| o.txn_id),
                source_call: None,
                kind: f.kind.clone(),
                severity: f.severity.as_str().into(),
                path: f.path.clone(),
                message: finding_message(f, &report.target, Some(r)),
                detail_json: Some(mascc_stig_core::json::stringify(&detail)),
                dedupe_key: dedupe_key(f, r),
                coalesce_key: None,
                created_at: opts.now,
            })?;
            if inserted {
                out.queued += 1;
                if !got.contains(r) {
                    got.push(r.clone());
                }
            } else {
                out.duplicates += 1;
            }
        }
    }
    for (r, ws, fs) in access.into_iter() {
        match access::enqueue(db, report, &r, &ws, &fs, opts.now)? {
            access::Outcome::Queued => {
                out.queued += 1;
                if !got.contains(&r) {
                    got.push(r);
                }
            }
            access::Outcome::Updated | access::Outcome::Same => out.duplicates += 1,
        }
    }
    out.recipients = got;
    Ok(out)
}

/// A finding about one call's access: told only to the sessions whose calls made it (spec/hooks.md, "Who is told").
pub fn is_access_finding(f: &Finding) -> bool {
    f.kind == "isolation_violation" && f.violation.as_deref() == Some("cross_workspace")
}

/// Who of the work's `recipients` a finding goes to: every session of the work, but an access finding only to the
/// top-level sessions (a subagent's: its parent's) whose calls made the access.
fn finding_recipients(db: &Db, f: &Finding, recipients: &[String]) -> Result<Vec<String>> {
    if !is_access_finding(f) || f.call_ids.is_empty() {
        return Ok(recipients.to_vec());
    }
    let mut st = db.conn().prepare_cached("SELECT COALESCE(s.parent_id, s.id) FROM call c JOIN session s ON s.id = c.session_id WHERE c.id = ?")?;
    let mut made: HashSet<String> = HashSet::new();
    for id in &f.call_ids {
        if let Some(sid) = st.query_map([id], |r| r.get::<_, String>(0))?.next() {
            made.insert(sid?);
        }
    }
    Ok(recipients.iter().filter(|r| made.contains(*r)).cloned().collect())
}

/// One landed change a delivered live notice was about: a function (or a file, without a parser) and whether the
/// recipient's work concerns it.
struct LandedItem {
    path: String,
    /// "h0 (its signature)", or the file's path.
    what: String,
    /// The recipient's work uses it (calls it or reads its value in the lines it changed), or changes it, or its live
    /// warning said so, or mascc can't tell.
    concerns: bool,
    kind: String,
    /// The live notice it came from (lower: the agent was told earlier).
    notice: i64,
    /// Callers depend on it (a signature, a return value, a removal or rename).
    contract: bool,
}

/// What one landing (a commit of one source work) brought that a recipient was warned about while it was live.
struct LandedGroup {
    recipient: String,
    source_session: Option<String>,
    source_txn: i64,
    commit: String,
    items: Vec<LandedItem>,
    changes: Vec<Value>,
}

/// "a", "a and b", "a, b and c", "a, b, c (+2 more)".
fn name_list(xs: &[&str]) -> String {
    match xs.len() {
        0 => String::new(),
        1 => xs[0].to_string(),
        2 | 3 => format!("{} and {}", xs[..xs.len() - 1].join(", "), xs[xs.len() - 1]),
        n => format!("{} (+{} more)", xs[..3].join(", "), n - 3),
    }
}

/// A live warning becoming true on the target is new information, even when per-read validation has no finding.
/// One landing gives a recipient at most one warning: the functions it changed that the recipient was warned about
/// and that its work concerns (`LandedItem::concerns`). The others (functions the recipient only read, a caller the
/// lander adapted) are not named; with `warn.relevance: lines` (`lines`) they are summed up in the same line. When its
/// work uses none of them yet, the warning names one: a contract change it was told about first. Names are listed
/// contract changes first, then in the order the agent was told about them.
#[allow(clippy::too_many_arguments)]
fn enqueue_landed_notices(
    db: &Db, report: &TxnReport, cwd: &str, recipients: &[String], now: i64, out: &mut NotifyResult, got: &mut Vec<String>, mode: RefreshMode, refreshes: bool, lines: bool,
) -> Result<()> {
    let Some(target_tip) = report.snapshot.target_tip.as_deref() else { return Ok(()) };
    let notices: Vec<NotificationRow> = {
        let mut st = db.conn().prepare_cached(
            "SELECT * FROM notification WHERE recipient_txn = ? AND delivered_at IS NOT NULL
    AND coalesce_key LIKE 'live:%' AND source_txn IS NOT NULL AND source_txn != ? AND path IS NOT NULL ORDER BY id DESC",
        )?;
        let rows = st.query_map(params![report.txn.id, report.txn.id], NotificationRow::from_row)?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    // The recipient's changed lines and the names they use, built at the first question.
    let work: OnceCell<Vec<OwnedWork>> = OnceCell::new();
    let work = || work.get_or_init(|| report.snapshot.base.as_deref().map(|b| work_lines(cwd, b, &report.txn.workspace, &report.write_set)).unwrap_or_default());
    let refs: OnceCell<NameRefs> = OnceCell::new();
    let ws = report.txn.workspace.clone();
    let refs = || {
        refs.get_or_init(|| {
            let ws = ws.clone();
            let mut r = NameRefs::new(Some(Box::new(move |rel: &str| read_workspace(&ws, rel))));
            for w in work() {
                r.add(&w.path, &w.content, Lines::Set(&w.lines), AddOpts::default());
            }
            r
        })
    };
    // Work mascc can't read (a parsed file it changed, none read back): every change concerns it.
    let unreadable = || work().is_empty() && report.write_set.iter().any(|f| lang_for(f).is_some());
    let mut groups: Vec<LandedGroup> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for n in notices {
        let (Some(source_txn), Some(path)) = (n.source_txn, n.path.clone()) else { continue };
        let key = format!("{}:{}:{}", n.recipient_session, source_txn, path);
        if seen.contains(&key) || !recipients.contains(&n.recipient_session) {
            continue;
        }
        seen.insert(key.clone());
        let Some(writer) = db.get_txn(source_txn)? else { continue };
        let Some(change) = txn_change(db, cwd, &writer, target_tip)? else { continue };
        let To::Commit(commit) = &change.to else { continue };
        if !change.landed_in {
            continue;
        }
        if let Some(tip) = report.snapshot.tip.as_deref() {
            if git_maybe(cwd, &["merge-base", "--is-ancestor", commit, tip]).is_some() {
                continue;
            }
        }
        let before = blob_at(cwd, &change.from, &path);
        let after = blob_at(cwd, commit, &path);
        if before == after {
            continue;
        }
        let lang = lang_for(&path);
        let before_text = before.and_then(|b| mascc_stig_git::batch::blob(cwd, &b));
        let after_text = after.and_then(|a| mascc_stig_git::batch::blob(cwd, &a));
        let changes = match (lang, &before_text, &after_text) {
            (Some(l), Some(b), Some(a)) => symbol_diff(b, a, l),
            _ => None,
        };
        if changes.as_ref().is_some_and(|c| c.is_empty()) {
            continue;
        }
        let detail: Option<Value> = n.detail_json.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok());
        let warned: Option<Vec<String>> = detail
            .as_ref()
            .and_then(|d| d.get("changes").and_then(|c| c.as_array()).map(|a| a.iter().filter_map(|w| w.get("symbol").and_then(|s| s.as_str()).map(String::from)).collect()));
        // The live warning said the recipient calls it, or changes it too.
        let told_use = detail.as_ref().and_then(|d| d.get("reason")).and_then(Value::as_str).is_some_and(|r| r == "calls" || r == "both");
        let matching: Option<Vec<&mascc_stig_lang::livesymbols::SymbolChange>> = changes.as_ref().map(|cs| match &warned {
            Some(w) => cs.iter().filter(|c| w.contains(&c.qualname)).collect(),
            None => cs.iter().collect(),
        });
        if matching.as_ref().is_some_and(|m| m.is_empty()) {
            continue;
        }
        let gi = match groups.iter().position(|g| g.recipient == n.recipient_session && g.source_txn == source_txn && &g.commit == commit) {
            Some(i) => i,
            None => {
                groups.push(LandedGroup { recipient: n.recipient_session.clone(), source_session: n.source_session.clone(), source_txn, commit: commit.clone(), items: vec![], changes: vec![] });
                groups.len() - 1
            }
        };
        let g = &mut groups[gi];
        match &matching {
            None => g.items.push(LandedItem { path: path.clone(), what: path.clone(), concerns: true, kind: n.kind.clone(), notice: n.id, contract: true }),
            Some(m) => {
                for c in m {
                    let facet = if c.facets.contains(&ChangeFacet::Returns) {
                        Some("what it returns")
                    } else if c.facets.contains(&ChangeFacet::Signature) {
                        Some("its signature")
                    } else {
                        None
                    };
                    let concerns = told_use
                        || unreadable()
                        || refs().resolves(&path, &c.qualname, &[before_text.as_deref(), after_text.as_deref()]) != Resolution::No;
                    g.items.push(LandedItem {
                        path: path.clone(),
                        what: format!("{}{}", c.qualname, facet.map(|f| format!(" ({f})")).unwrap_or_default()),
                        concerns,
                        kind: n.kind.clone(),
                        notice: n.id,
                        contract: c.contract,
                    });
                }
            }
        }
        if let Some(cs) = &changes {
            let concerned: Vec<&str> = g.items.iter().filter(|i| i.path == path && i.concerns).map(|i| i.what.as_str()).collect();
            g.changes.extend(cs.iter().map(|c| {
                let yes = concerned.iter().any(|w| *w == c.qualname || w.starts_with(&format!("{} (", c.qualname)));
                json!({"symbol": c.qualname, "facets": c.facets, "status": c.status, "contract": c.contract, "path": path, "concerns": yes})
            }));
        }
    }
    let t = &report.target;
    for g in groups {
        let mut items: Vec<&LandedItem> = g.items.iter().collect();
        // Contract changes first, then in the order the agent was told about them.
        items.sort_by_key(|i| (!i.contract, i.notice));
        let mut named: Vec<&LandedItem> = items.iter().copied().filter(|i| i.concerns).collect();
        let mut others: Vec<&LandedItem> = items.iter().copied().filter(|i| !i.concerns).collect();
        if named.is_empty() {
            // Nothing its work uses yet (it read them, and may be about to): the change it was told about first.
            named.push(others.remove(0));
        }
        let label = match &g.source_session {
            Some(s) => db.get_session(s)?.and_then(|s| s.label),
            None => None,
        };
        let who = agent_word(label.as_deref(), g.source_session.as_deref().unwrap_or(""));
        let names = |xs: &[&LandedItem]| name_list(&xs.iter().map(|i| i.what.as_str()).collect::<Vec<_>>());
        let what = if lines && !others.is_empty() {
            let n = others.len();
            format!("{} (and to {n} other {} you only read: {})", names(&named), if n == 1 { "function" } else { "functions" }, names(&others))
        } else {
            names(&named)
        };
        let mut paths: Vec<&str> = vec![];
        for i in &g.items {
            if !paths.contains(&i.path.as_str()) {
                paths.push(&i.path);
            }
        }
        // What to update, by the kind of the files the message names for its work (not the files of changes it only
        // read: a landing of settings and pages that also changed a helper's docstring is not "calls").
        let mut named_paths: Vec<&str> = vec![];
        for i in &named {
            if !named_paths.contains(&i.path.as_str()) {
                named_paths.push(&i.path);
            }
        }
        let update = mascc_stig_lang::names::update_what(named_paths.iter().copied());
        let message = match mode {
            RefreshMode::Off => format!("{t} now has {who}'s change to {what}."),
            _ if refreshes => format!("{t} now has {who}'s change to {what}. {}", pending_sentence(t)),
            _ => format!("{t} now has {who}'s change to {what}. Bring {t} into your workspace (`git merge --autostash {t}`) and update your {update}."),
        };
        let lead = named[0];
        let mut detail = serde_json::Map::new();
        detail.insert("relevant".into(), json!(true));
        detail.insert("landed".into(), json!(true));
        detail.insert("commit".into(), json!(g.commit));
        detail.insert("paths".into(), json!(paths));
        if refreshes {
            detail.insert("hold".into(), json!("refresh"));
        }
        if !g.changes.is_empty() {
            detail.insert("changes".into(), Value::Array(g.changes.clone()));
        }
        let inserted = db.enqueue_notification(&NewNotification {
            recipient_session: g.recipient.clone(),
            recipient_txn: Some(report.txn.id),
            source_session: g.source_session.clone(),
            source_txn: Some(g.source_txn),
            source_call: None,
            kind: lead.kind.clone(),
            severity: "high".into(),
            path: Some(lead.path.clone()),
            message,
            detail_json: Some(mascc_stig_core::json::stringify(&Value::Object(detail))),
            dedupe_key: format!("landed:{t}:{}:{}:{}", g.recipient, g.source_txn, g.commit),
            coalesce_key: None,
            created_at: now,
        })?;
        if inserted {
            out.queued += 1;
            if !got.contains(&g.recipient) {
                got.push(g.recipient.clone());
            }
        } else {
            out.duplicates += 1;
        }
    }
    Ok(())
}

/// `check:<kind>:<txnId>:<path>:<sorted other commits, or other txn>:<recipient>` — stable across re-runs.
pub fn dedupe_key(f: &Finding, recipient: &str) -> String {
    if is_outgoing(f) {
        if let Some(callers) = f.callers.as_ref().filter(|c| !c.is_empty()) {
            let mut v: Vec<String> = callers.iter().map(|c| format!("{}\t{}", c.path, c.text)).collect();
            mascc_stig_git::git::sort_js(&mut v);
            return format!("check:write_skew_outgoing:{}:{}:{}:{recipient}", f.txn_id, f.path.as_deref().unwrap_or(""), &sha1_hex(&v.join("\n"))[..16]);
        }
    }
    let o = f.other.as_ref();
    let other = match o {
        Some(o) if o.commits.as_ref().is_some_and(|c| !c.is_empty()) => {
            let mut c = o.commits.clone().unwrap();
            mascc_stig_git::git::sort_js(&mut c);
            c.join(",")
        }
        Some(o) if o.txn_id.is_some() => format!("txn{}", o.txn_id.unwrap()),
        Some(o) => o.session_id.clone().or_else(|| o.workspace.clone()).unwrap_or_default(),
        None => String::new(),
    };
    format!("check:{}:{}:{}:{other}:{recipient}", f.kind, f.txn_id, f.path.as_deref().unwrap_or(""))
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

fn range(r: Option<(i64, i64)>) -> String {
    match r {
        None => String::new(),
        Some((a, b)) if a == b => format!("L{a}"),
        Some((a, b)) => format!("L{a}-{b}"),
    }
}

fn commit_list(commits: Option<&Vec<String>>) -> String {
    let Some(c) = commits.filter(|c| !c.is_empty()) else { return String::new() };
    let shown = c.iter().take(3).map(|x| short(x)).collect::<Vec<_>>().join(", ");
    if c.len() > 3 {
        format!("{shown} +{} more", c.len() - 3)
    } else {
        shown
    }
}

fn basename(p: &str) -> &str {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or(p)
}

/// Who the other side is: "main" for committed work, "workspace wt-b (txn #3)" for live work.
fn other_who(f: &Finding, target: &str) -> String {
    let commits = f.other.as_ref().and_then(|o| o.commits.as_ref()).is_some_and(|c| !c.is_empty());
    if f.live || !commits {
        let wt = f
            .other
            .as_ref()
            .and_then(|o| o.workspace.as_deref())
            .map(|w| mascc_stig_git::attached::name_at(w).unwrap_or_else(|| format!("workspace {}", basename(w))))
            .unwrap_or_else(|| "another agent".into());
        return match f.other.as_ref().and_then(|o| o.txn_id) {
            Some(id) => format!("{wt} (txn #{id})"),
            None => wt,
        };
    }
    target.to_string()
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(n)` in UTF-16 units (lossy at a split surrogate pair, as JS would leave a lone surrogate).
fn slice_from(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16_lossy(&u[n.min(u.len())..])
}

fn slice_to(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16_lossy(&u[..n.min(u.len())])
}

/// An agent-facing sentence, addressed to the agent as "you".
/// What clears a committed stale_read (si.rs `informer`): reading the target's version of the file, and no line of the
/// change that uses what changed written before that read. A line counts as resting on the newest read of the file
/// before it was written, so re-reading alone leaves lines written earlier flagged, even when they are correct.
pub fn stale_read_clears(target: &str) -> String {
    format!(
        "To clear this: bring {target} in if you haven't, read the file again, then rewrite the lines of your change that use what changed; each line counts as resting on the newest read of the file before it was written, so lines written before your re-read keep this warning even if they are correct."
    )
}

/// Messages that carry their own remedy get twice the room: an outgoing write_skew (the calls it breaks) and a
/// committed stale_read (what clears it).
fn long_message(f: &Finding) -> bool {
    is_outgoing(f) || (f.kind == "stale_read" && !f.live)
}

pub fn finding_message(f: &Finding, target: &str, recipient: Option<&str>) -> String {
    let path = f.path.as_deref().unwrap_or("a file");
    let mut msg = build_message(f, path, target, recipient);
    let max = if long_message(f) { 2 * MAX_MESSAGE } else { MAX_MESSAGE };
    let over = utf16_len(&msg) as i64 - max as i64;
    if let Some(p) = f.path.as_deref() {
        if over > 0 && utf16_len(p) as i64 - over > 12 {
            msg = build_message(f, &format!("…{}", slice_from(p, (over + 1) as usize)), target, recipient);
        }
    }
    if utf16_len(&msg) > max {
        format!("{}…", slice_to(&msg, max - 1))
    } else {
        msg
    }
}

/// `s.replace(/^[^:]+: /, rep)`.
/// The reverse write skew (symbolic.rs `reverse_write_skew_findings`, direction `incoming`): the work changed a
/// signature, and the target (or a peer) added uses of it. Its own message says so; the incoming template ("main
/// changed the signature of …") would say the opposite of what happened.
fn is_reverse_skew(f: &Finding) -> bool {
    f.kind == "write_skew"
        && f.direction.as_deref() != Some("outgoing")
        && f.path.as_deref().and_then(|p| f.message.strip_prefix(p)).and_then(|m| m.strip_prefix(": ")).is_some_and(|m| m.starts_with("you changed ") || m.starts_with("you removed or renamed "))
}

/// A reverse write skew that an outgoing finding of the same report already covers (the same definition and symbols,
/// both landed or both live): the agent is told once.
fn covered_reverse(f: &Finding, all: &[Finding]) -> bool {
    is_reverse_skew(f) && all.iter().any(|o| o.kind == "write_skew" && o.direction.as_deref() == Some("outgoing") && o.path == f.path && o.symbols == f.symbols && o.live == f.live)
}

fn replace_lead(s: &str, rep: &str) -> String {
    if let Some(i) = s.find(": ") {
        if i > 0 && !s[..i].contains(':') {
            return format!("{rep}{}", &s[i + 2..]);
        }
    }
    s.to_string()
}

/// `s.replace(/^[^:]+? (?=L\d|the file)/, rep)`: the shortest colon-free prefix ending in a space before `L<digit>` or
/// `the file`.
fn replace_lead_before_where(s: &str, rep: &str) -> String {
    for (i, c) in s.char_indices() {
        if c == ':' {
            break;
        }
        if c == ' ' && i > 0 {
            let rest = &s[i + 1..];
            let b = rest.as_bytes();
            if (b.len() >= 2 && b[0] == b'L' && b[1].is_ascii_digit()) || rest.starts_with("the file") {
                return format!("{rep}{rest}");
            }
        }
    }
    s.to_string()
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(a) => a.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn build_message(f: &Finding, file: &str, target: &str, recipient: Option<&str>) -> String {
    let mine = range(f.lines);
    let theirs = range(f.other_lines);
    let commits = commit_list(f.other.as_ref().and_then(|o| o.commits.as_ref()));
    let who = other_who(f, target);
    let where_ = |lines: &str| if lines.is_empty() { file.to_string() } else { format!("{lines} of {file}") };
    let paren = |c: &str| if c.is_empty() { String::new() } else { format!(" ({c})") };
    match f.kind.as_str() {
        "ww" => {
            if f.live {
                if f.severity == Severity::High {
                    format!(
                        "{who} is also changing {} (uncommitted), overlapping your change to {}; coordinate before integrating: whoever integrates second will conflict.",
                        where_(&theirs),
                        if mine.is_empty() { "it" } else { &mine }
                    )
                } else {
                    format!(
                        "{who} is also changing {file} (uncommitted){}; expect to merge with it, and re-check after it lands.",
                        if theirs.is_empty() { String::new() } else { format!(" at {theirs}") }
                    )
                }
            } else if f.severity == Severity::High {
                format!(
                    "{target} changed {}{} after your snapshot, overlapping your change{}; rebase onto {target}, resolve the conflict, then run `mascc check` again.",
                    where_(&theirs),
                    paren(&commits),
                    if mine.is_empty() { String::new() } else { format!(" to {mine}") }
                )
            } else {
                format!("{target} changed other lines of {file}{} that you also changed; rebase onto {target} and review the combination before relying on it.", paren(&commits))
            }
        }
        "stale_read" => {
            if f.live {
                format!(
                    "{who} is changing {} (uncommitted){}; don't rely on that code staying as you saw it.",
                    where_(&theirs),
                    if mine.is_empty() { ", which you read".to_string() } else { format!(", which you read at {mine}") }
                )
            } else if f.precision == "names" {
                // A file without a parser: what clears it is the lines that name what changed, not a read.
                format!(
                    "{target} changed {}{} since a version you read{}. {}.",
                    where_(&theirs),
                    paren(&commits),
                    if mine.is_empty() { String::new() } else { format!(" (you read {mine})") },
                    upper_first(&mascc_stig_core::diagnostic::names_stale_hint(f, target))
                )
            } else {
                format!(
                    "Re-read {file} before relying on it; {target} changed {}{} after you read it{}. {}",
                    if theirs.is_empty() { "it" } else { &theirs },
                    paren(&commits),
                    if mine.is_empty() { String::new() } else { format!(" (you read {mine})") },
                    stale_read_clears(target)
                )
            }
        }
        "write_skew" => {
            if f.direction.as_deref() == Some("outgoing") || is_reverse_skew(f) {
                return format!("{}.", replace_lead(&f.message, &format!("{file}: ")));
            }
            if f.symbols.as_ref().is_some_and(|s| s.iter().any(|x| x.ends_with(" (returns)"))) {
                return replace_lead_before_where(&f.message, &format!("{file} "));
            }
            let sym = f.symbols.as_ref().and_then(|s| s.first()).map(|s| s.strip_suffix(" (signature)").unwrap_or(s).to_string()).unwrap_or_else(|| "a symbol you use".into());
            if f.live {
                format!("{who} is changing the signature of {sym} (uncommitted), which your change at {} uses; adapt to it after it lands, or coordinate now.", where_(&mine))
            } else {
                format!(
                    "{target} changed the signature of {sym}{}, which your change at {} uses; rebase onto {target} and update your code to the new signature.",
                    paren(&commits),
                    where_(&mine)
                )
            }
        }
        "read_version_mismatch" => format!("{}. Rebase onto {target}, fix that line, then land again.", replace_lead(&f.message, &format!("{file}: "))),
        "phantom" => format!("Your search results are out of date: {}.", f.message.strip_prefix("your search ").unwrap_or(&f.message)),
        "isolation_violation" => {
            if f.violation.as_deref() == Some("cross_workspace") {
                let wt = f.other.as_ref().and_then(|o| o.workspace.as_deref()).map(basename).unwrap_or("another workspace");
                format!(
                    "Isolation broken: you accessed {}workspace {wt}, another agent's uncommitted work, so your transaction is no longer isolated from theirs. To get back: use the copy in your own workspace, and read that file there again.",
                    if f.path.is_some() { format!("{file} in ") } else { String::new() }
                )
            } else {
                let sid = f.other.as_ref().and_then(|o| o.session_id.as_deref());
                let other = match sid {
                    Some(s) if Some(s) != recipient => format!("session {} is", &s[..s.len().min(8)]),
                    _ => "another agent session is".into(),
                };
                format!(
                    "Isolation broken: {other} working in your workspace at the same time, so you see each other's uncommitted edits. To get back: move one of you to its own workspace (git worktree add, or workspaces.shared: \"steer\")."
                )
            }
        }
        _ => f.message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leads() {
        assert_eq!(replace_lead("a/b.py: x: y", "F: "), "F: x: y");
        assert_eq!(replace_lead_before_where("a/b.py L3-4: foo", "F "), "F L3-4: foo");
        assert_eq!(replace_lead_before_where("a b the file x", "F "), "F the file x");
    }

    #[test]
    fn a_stale_read_says_what_clears_it() {
        let mut f = Finding::new("stale_read", Severity::High, 1, "pkg/geo.py: you read L4 at your snapshot; main has since changed L4");
        f.path = Some("pkg/geo.py".into());
        f.lines = Some((4, 4));
        f.other_lines = Some((4, 5));
        let m = finding_message(&f, "main", None);
        assert!(m.starts_with("Re-read pkg/geo.py before relying on it; main changed L4-5 after you read it (you read L4). To clear this: bring main in if you haven't, read the file again, then rewrite the lines"), "{m}");
        assert!(m.ends_with("keep this warning even if they are correct."), "{m}");
        // A long path still leaves the remedy whole.
        f.path = Some(format!("{}/geo.py", "deep/".repeat(30)));
        assert!(finding_message(&f, "main", None).ends_with("even if they are correct."));
        // A live one (uncommitted work) has nothing to clear yet.
        f.live = true;
        assert!(!finding_message(&f, "main", None).contains("To clear this"));
    }
}
