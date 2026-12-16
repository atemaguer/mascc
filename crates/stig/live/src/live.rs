//! Live concurrency feedback inside the hook. Pure SQLite, no git:
//! - generate: after an agent's tool call, compare its file accesses with other open transactions' accesses to the same
//!   workspace-relative paths, and queue notices;
//! - deliver: take the queued notices of one delivery, formatted for `additionalContext`;
//! - leases: for paths whose policy action is deny/ask, one writer at a time.
//!
//! With warn.relevance 'symbol' (the default), a pair is judged by symbols where a parser and both texts are available
//! (mascc-stig-lang's `LiveSymbols`). Otherwise line ranges from two agents are compared only when both were taken against
//! the same file version (equal version_before), and the judgement is file-level when they weren't.

use std::collections::{HashMap, HashSet};

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::agent::agent_word;
use mascc_stig_core::rules::{direction_on, rule_on, Rules};
use mascc_stig_core::policy::Relevance;
use mascc_stig_core::{NewNotification, NotificationRow, Policy, Severity};
use mascc_stig_check::RepoContext;
use crate::names::{Common, Judged, NamesCache, NamesVerdict};
use crate::signals::TakeOptions;
use mascc_stig_lang::callers::{call_sites, callee_changes, change_words, site_list, CallSite, Form};
use mascc_stig_lang::js::{norm, posix, utf16_len};
use mascc_stig_lang::livesymbols::{contracts, ChangeKind, LiveSymbols, Party, Reason, Status, SymbolChange, Verdict, Where as UseWhere, Writer};
use mascc_stig_lang::parse::lang_for;
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

use crate::util::{js_round, rows, stringify, workspace_at, TXN_WS};
use mascc_stig_core::Workspace;

type Range = (i64, i64);

pub fn sev_rank(s: &str) -> u8 {
    match s {
        "high" => 3,
        "medium" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn max_sev<'a>(a: &'a str, b: &'a str) -> &'a str {
    if sev_rank(a) >= sev_rank(b) {
        a
    } else {
        b
    }
}

pub fn at_least(s: &str, min: &str) -> bool {
    sev_rank(s) >= sev_rank(min)
}

/// Who an agent's tool call is, for live warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub session_id: String,
    /// Top-level session (subagents fold into their parent).
    pub root: String,
    pub txn_id: Option<i64>,
    /// The workspace it works in.
    pub workspace: Option<Workspace>,
    pub branch: Option<String>,
    pub label: Option<String>,
}

impl Who {
    /// Where its workspace is (its locator), for messages and notices.
    fn locator(&self) -> Option<&str> {
        self.workspace.as_ref().map(|w| w.locator.as_str())
    }
}

pub(crate) fn my_name(me: &Who) -> String {
    match &me.workspace {
        Some(w) => agent_name(me.label.as_deref(), &me.session_id, &w.locator, me.branch.as_deref()),
        None => agent_word(me.label.as_deref(), &me.session_id),
    }
}

/// "t3 (workspace wt-t3, branch t3)"; without a label and with an opaque session id, "another agent (workspace wt-t3,
/// branch t3)" ([`agent_word`]).
pub fn agent_name(label: Option<&str>, session_id: &str, txn_workspace: &str, branch: Option<&str>) -> String {
    // An attached work is named by its labels, never by its directory or branch: "reviewer (for Alice; "Billing")"; its
    // agent is its session's label, else the one its attach gave.
    if let Some(l) = mascc_stig_git::attached::name_at(txn_workspace) {
        let agent = label.map(str::to_string).or_else(|| mascc_stig_git::attached::agent_at(txn_workspace));
        return format!("{} ({l})", agent_word(agent.as_deref(), session_id));
    }
    let who = agent_word(label, session_id);
    // Another host's workspace has no directory here (a locator is machine-local and never exported,
    // spec/distributed.md §7 "Machine-local identifiers"): named by its agent and branch.
    if txn_workspace.is_empty() {
        return match branch.filter(|b| !b.is_empty()) {
            Some(b) => format!("{who} (branch {b})"),
            None => who,
        };
    }
    let b = branch.filter(|b| !b.is_empty()).map(|b| format!(", branch {b}")).unwrap_or_default();
    format!("{who} (workspace {}{b})", posix::basename(txn_workspace))
}

/// The top-level session of a session (subagents fold into their parent).
pub fn root_of(db: &SqliteStore, session_id: &str) -> StoreResult<String> {
    let parent: Option<Option<String>> = db.one("SELECT parent_id FROM session WHERE id = ?", [session_id])?;
    Ok(match parent.flatten() {
        Some(p) => p,
        None => match session_id.find('/') {
            Some(i) => session_id[..i].to_string(),
            None => session_id.to_string(),
        },
    })
}

#[derive(Debug, Clone)]
struct PeerAccess {
    access_id: i64,
    mode: String,
    line_start: Option<i64>,
    line_end: Option<i64>,
    old_start: Option<i64>,
    old_end: Option<i64>,
    version_before: Option<String>,
    call_id: i64,
    session_id: String,
    root: String,
    txn_id: i64,
    txn_workspace: Workspace,
    branch: Option<String>,
    label: Option<String>,
    tool_name: Option<String>,
    input_json: Option<String>,
}

/// Accesses to a resource by other agents' open transactions, on their own workspace's copy.
fn peer_accesses(db: &SqliteStore, resource_id: i64, me: &Who) -> StoreResult<Vec<PeerAccess>> {
    let all = rows(
        db,
        "SELECT a.id, a.mode, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before, c.id, c.session_id,
                COALESCE(s.parent_id, c.session_id), c.txn_id, t.workspace_id, t.repository, t.kind, t.machine, t.locator, t.branch,
                COALESCE(s.label, ps.label), c.tool_name, c.input_json, a.workspace_id
         FROM access a
         JOIN call c ON c.id = a.call_id
         JOIN txn_workspace t ON t.id = c.txn_id
         LEFT JOIN session s ON s.id = c.session_id
         LEFT JOIN session ps ON ps.id = s.parent_id
         WHERE a.resource_id = ? AND t.status = 'open' AND a.mode IN ('read', 'write')
         ORDER BY a.id",
        [resource_id],
        |r| {
            Ok((
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(20)?,
                PeerAccess {
                    access_id: r.get(0)?,
                    mode: r.get(1)?,
                    line_start: r.get(2)?,
                    line_end: r.get(3)?,
                    old_start: r.get(4)?,
                    old_end: r.get(5)?,
                    version_before: r.get(6)?,
                    call_id: r.get(7)?,
                    session_id: String::new(),
                    root: String::new(),
                    txn_id: r.get(10)?,
                    txn_workspace: workspace_at(r, 11)?,
                    branch: r.get(16)?,
                    label: r.get(17)?,
                    tool_name: r.get(18)?,
                    input_json: r.get(19)?,
                },
            ))
        },
    )?;
    Ok(all
        .into_iter()
        .filter_map(|(sid, root, acc_wt, mut p)| {
            let sid = sid?;
            let root = root.unwrap_or_default();
            if root == me.root || acc_wt.as_ref().is_some_and(|w| *w != p.txn_workspace.id) {
                return None;
            }
            p.session_id = sid;
            p.root = root;
            Some(p)
        })
        .collect())
}

fn overlaps(a: Range, b: Range) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

/// `the file`, `before L3`, `L3`, `L3-5`.
pub fn fmt_range(r: Option<Range>) -> String {
    match r {
        None => "the file".into(),
        Some((a, b)) if b < a => format!("before L{a}"),
        Some((a, b)) if a == b => format!("L{a}"),
        Some((a, b)) => format!("L{a}-{b}"),
    }
}

/// Lines an access concerns in its pre-image coordinates (reads: lines seen; writes: lines replaced).
fn pre_range(mode: &str, ls: Option<i64>, le: Option<i64>, os: Option<i64>, oe: Option<i64>) -> Option<Range> {
    if mode == "write" {
        return Some((os?, oe?));
    }
    Some((ls?, le?))
}

fn peer_range(p: &PeerAccess) -> Option<Range> {
    pre_range(&p.mode, p.line_start, p.line_end, p.old_start, p.old_end)
}

/// `t.length > 80 ? t.slice(0, 80) + '…' : t` after collapsing whitespace.
fn clip80(s: &str) -> String {
    let t = norm(s);
    if utf16_len(&t) > 80 {
        format!("{}…", mascc_stig_lang::js::slice_utf16_prefix(&t, 80))
    } else {
        t
    }
}

/// `t`, cut to `n` characters (UTF-16) with an ellipsis.
pub fn clip(t: &str, n: usize) -> String {
    if utf16_len(t) > n {
        format!("{}…", mascc_stig_lang::js::slice_utf16_prefix(t, n))
    } else {
        t.to_string()
    }
}

/// Short description of what a write call did, from its (truncated) input.
fn change_snippet(tool_name: Option<&str>, input_json: Option<&str>) -> String {
    let Some(input) = input_json.filter(|s| !s.is_empty()) else { return String::new() };
    let Ok(i) = serde_json::from_str::<Value>(input) else { return String::new() };
    let s = |v: Option<&Value>| match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => mascc_stig_lang::js::to_js_string(v),
    };
    if tool_name == Some("Edit") {
        if let Some(old) = i.get("old_string").and_then(Value::as_str) {
            return format!("`{}` → `{}`", clip80(old), clip80(&s(i.get("new_string"))));
        }
    }
    // A host's generic write names only its file (its lines come from a diff): it rewrote nothing.
    if tool_name == Some("Write") && i.get("content").is_some() {
        return "rewrote the file".into();
    }
    String::new()
}

/// Where a notice comes from.
#[derive(Debug, Clone)]
pub struct Source {
    pub session_id: String,
    pub txn_id: Option<i64>,
    pub call_id: i64,
    pub access_id: i64,
}

struct Candidate<'a> {
    recipient: &'a str,
    recipient_txn: Option<i64>,
    source: &'a Source,
    kind: &'a str,
    severity: &'a str,
    path: &'a str,
    message: String,
    detail: Value,
    withheld: bool,
}

/// Queue a live notice, merging into an undelivered one about the same (recipient, source txn, path, kind). A notice
/// whose rule is "off" is not queued.
fn queue(db: &SqliteStore, rules: &Rules, c: Candidate<'_>, now: i64) -> StoreResult<()> {
    let outgoing = c.detail.get("direction").and_then(Value::as_str) == Some("outgoing");
    if !rule_on(rules, c.kind, Some(if outgoing { "outgoing" } else { "incoming" })) {
        return Ok(());
    }
    // write_skew's outgoing direction (calls that break) coalesces apart from the incoming one.
    let kind_key = if c.kind == "write_skew" && outgoing { "write_skew_outgoing" } else { c.kind };
    let src = c.source.txn_id.map(|t| t.to_string()).unwrap_or_else(|| c.source.session_id.clone());
    let coalesce = format!("live:{kind_key}:{}:{src}:{}{}", c.recipient, c.path, if c.withheld { ":withheld" } else { "" });
    let existing: Option<(i64, String)> = db
        .conn()
        .prepare_cached("SELECT id, severity FROM notification WHERE coalesce_key = ? AND delivered_at IS NULL ORDER BY id DESC LIMIT 1")?
        .query_row([&coalesce], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let detail = stringify(&c.detail);
    if let Some((id, sev)) = existing {
        db.conn().execute(
            "UPDATE notification SET severity = ?, message = ?, detail_json = ?, source_call = ?, created_at = ? WHERE id = ?",
            params![max_sev(&sev, c.severity), c.message, detail, c.source.call_id, now, id],
        )?;
        return Ok(());
    }
    db.enqueue_notification(&NewNotification {
        recipient_session: c.recipient.to_string(),
        recipient_txn: c.recipient_txn,
        source_session: Some(c.source.session_id.clone()),
        source_txn: c.source.txn_id,
        source_call: Some(c.source.call_id),
        kind: c.kind.to_string(),
        severity: c.severity.to_string(),
        path: Some(c.path.to_string()),
        message: c.message,
        detail_json: Some(detail),
        dedupe_key: format!("{coalesce}:{}", c.source.access_id),
        coalesce_key: Some(coalesce),
        created_at: now,
    })?;
    Ok(())
}

/// One of my accesses, as the live warnings compare it.
#[derive(Debug, Clone)]
pub struct MyAccess {
    pub access_id: i64,
    pub resource_id: i64,
    pub path: String,
    /// "read" | "write".
    pub mode: String,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub old_start: Option<i64>,
    pub old_end: Option<i64>,
    pub version_before: Option<String>,
}

impl MyAccess {
    fn range(&self) -> Option<Range> {
        pre_range(&self.mode, self.line_start, self.line_end, self.old_start, self.old_end)
    }
}

/// Does txn have any recorded writes? (Stale reads matter more for transactions that act.)
fn txn_writes(db: &SqliteStore, txn_id: Option<i64>) -> StoreResult<bool> {
    let Some(t) = txn_id else { return Ok(false) };
    Ok(db.one::<i64>("SELECT 1 FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.mode = 'write' LIMIT 1", [t])?.is_some())
}

/// Has this session not ended, and was it seen in the last two hours (src/shared.ts OPEN_MS)?
fn session_open(db: &SqliteStore, session_id: &str, now: i64) -> StoreResult<bool> {
    let s: Option<(Option<i64>, Option<i64>)> = db
        .conn()
        .prepare_cached("SELECT ended_at, last_seen_at FROM session WHERE id = ?")?
        .query_row([session_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(s.is_some_and(|(e, l)| e.is_none() && l.unwrap_or(0) > now - 2 * 60 * 60 * 1000))
}

/// A holder in my own transaction is another session in the same checkout (shared mode): it holds the lease while its
/// session is open and was active within the lease's time.
fn shared_holder(db: &SqliteStore, session_id: &str, since: i64) -> StoreResult<bool> {
    let s: Option<(Option<i64>, Option<i64>)> = db
        .conn()
        .prepare_cached("SELECT ended_at, last_seen_at FROM session WHERE id = ?")?
        .query_row([session_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(s.is_some_and(|(e, l)| e.is_none() && l.unwrap_or(0) >= since))
}

pub(crate) const WW_TODO: &str = "Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate.";
const STALE_TODO: &str = "If your change depends on it, account for their change before integrating.";

/// A party of a symbol judgement.
fn party(txn_id: i64, workspace: &Workspace) -> Party {
    Party { txn_id, workspace: workspace.clone() }
}

fn range_json(r: Option<Range>) -> Value {
    match r {
        Some((a, b)) => json!([a, b]),
        None => Value::Null,
    }
}

/// After one of my tool calls: queue notices for everyone affected by my accesses.
/// - I wrote P: peers who read P get `stale_read`; peers who wrote P (and I) get `ww`.
/// - I read P: I get `stale_read` for peers' uncommitted writes to P (not in my snapshot).
///
/// Under warn.relevance 'symbol', a pair is judged by symbols when it can be: a notice whose change can't affect the
/// recipient's work is recorded with severity low and `detail.relevant: false`, and is not delivered. Otherwise it is
/// judged by lines.
#[allow(clippy::too_many_arguments)]
pub fn generate_live_notices(db: &SqliteStore, policy: &Policy, me: &Who, my_call_id: i64, mine: &[MyAccess], now: i64, texts: Vec<String>, ctx: Option<&RepoContext>) -> StoreResult<()> {
    if !policy.warn.enabled {
        return Ok(());
    }
    let rules = &policy.rules;
    // Info-level notices are recorded, not delivered.
    let min = "low";
    let peek = policy.warn.uncommitted;
    let see = |file: &str| if peek { format!("\n  {}", peek_sentence(file)) } else { String::new() };
    let mut sym = policy.warn.uses_symbols().then(|| LiveSymbols::new(db, texts).own(me.workspace.as_ref()));
    // Names (warn.relevance names, and auto for a file without a parser): made when first needed.
    let mut names: Option<NamesCache> = None;
    let my_party = match (me.txn_id, &me.workspace) {
        (Some(t), Some(w)) => Some(party(t, w)),
        _ => None,
    };
    // Two agents in one checkout share its files: there are no two versions to compare by symbols.
    let judge_pair = |sym: &mut Option<LiveSymbols>, a: &MyAccess, writer: Option<&Party>, recipient: Option<&Party>| -> StoreResult<Option<Verdict>> {
        let (Some(s), Some(w), Some(r)) = (sym.as_mut(), writer, recipient) else { return Ok(None) };
        if w.workspace == r.workspace || policy.warn.mode_for(crate::symbols::usable(&a.path)) != Relevance::Symbol {
            return Ok(None);
        }
        Ok(s.judge_pair(a.resource_id, &a.path, w, r)?)
    };
    let mut i_write: Option<bool> = None;
    let mut iw = |db: &SqliteStore| -> StoreResult<bool> {
        if i_write.is_none() {
            i_write = Some(txn_writes(db, me.txn_id)?);
        }
        Ok(i_write.unwrap_or(false))
    };
    for a in mine {
        if policy.rule_for(&a.path).action == "record" {
            continue;
        }
        let mut peers = peer_accesses(db, a.resource_id, me)?;
        if peers.is_empty() {
            continue;
        }
        // A file git ignores in the workspace it is in (build output) is nobody's uncommitted work: my write of it is
        // no stale read or write-write for anyone, nor a peer's write of it for me. Asked only when there are peers.
        if a.mode == "write" && me.locator().is_some_and(|w| mascc_stig_git::ignore::ignored(w, &a.path)) {
            continue;
        }
        peers.retain(|p| p.mode != "write" || !mascc_stig_git::ignore::ignored(&p.txn_workspace.locator, &a.path));
        if peers.is_empty() {
            continue;
        }
        let my_range = a.range();
        let roots: IndexSet<&str> = peers.iter().map(|p| p.root.as_str()).collect();
        for root in roots {
            let their_writes: Vec<&PeerAccess> = peers.iter().filter(|p| p.root == root && p.mode == "write").collect();
            let their_read = peers.iter().rfind(|p| p.root == root && p.mode == "read");
            let comparable = |p: &PeerAccess| p.version_before.is_some() && p.version_before == a.version_before;
            // The same checkout (shared mode): their writes are in the files I read, so a read is never stale.
            let shared = me.workspace.is_some() && peers.iter().any(|p| p.root == root && Some(&p.txn_workspace.id) == me.workspace.as_ref().map(|w| &w.id));
            if shared {
                // A session that has ended left its changes in the checkout: they are the files as they are now. A
                // session of the same owner (its harness says so) is that person's other chat: one party, no notice.
                if session_open(db, root, now)? && !mascc_stig_store::shared::same_owner(db, &me.root, root)? {
                    shared_notices(db, rules, me, my_call_id, a, my_range, root, &their_writes, their_read, min, now)?;
                }
                continue;
            }
            // Names: any text file (warn.relevance names; auto for a file without a parser). Texts it can't find are
            // judged by lines below.
            if let (Relevance::Names { parsed }, Some(s), Some(mp)) = (policy.warn.mode_for(crate::symbols::usable(&a.path)), sym.as_mut(), my_party.as_ref()) {
                let nc = names.get_or_insert_with(|| NamesCache::new(Common::load(db, ctx)));
                if names_pair(db, rules, nc, s, me, my_call_id, a, root, &peers, parsed, mp, now)? {
                    continue;
                }
            }
            if !their_writes.is_empty() {
                // Judge every one of their writes, not just the latest.
                let ev = assess(my_range, &their_writes, &comparable);
                let lead = ev.lead;
                let lead_party = party(lead.txn_id, &lead.txn_workspace);
                let edits = if ev.snippets.is_empty() { String::new() } else { format!(" ({})", ev.snippets.join("; ")) };
                let to_me = Source { session_id: lead.session_id.clone(), txn_id: Some(lead.txn_id), call_id: lead.call_id, access_id: lead.access_id };
                let from_me = Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: a.access_id };
                let lead_name = agent_name(lead.label.as_deref(), &lead.session_id, &lead.txn_workspace.locator, lead.branch.as_deref());
                if a.mode == "write" {
                    let severity = match ev.hit {
                        None => "medium",
                        Some(true) => "high",
                        Some(false) => "low",
                    };
                    let where_ = match ev.hit {
                        None => "the same file".to_string(),
                        Some(true) => format!("{} (you changed {})", fmt_range(ev.range), fmt_range(my_range)),
                        Some(false) => format!("other lines of this file ({})", fmt_range(ev.range)),
                    };
                    let todo = if ev.hit == Some(false) { "Review the combination before integrating." } else { WW_TODO };
                    let precision = if ev.hit.is_none() { "file" } else { "lines" };
                    // An identical edit in the same place: one of the two can drop it (spec/findings.md `duplicate`).
                    let theirs: Vec<(i64, Option<Range>)> = their_writes.iter().map(|p| (p.access_id, None)).collect();
                    let same = crate::dup::identical_to(db, a.access_id, &theirs)?;
                    let to_peer = same.map(|r| crate::dup::identical_sentence(r, false)).unwrap_or_default();
                    let to_me_extra = same.map(|r| crate::dup::identical_sentence(r, true)).unwrap_or_default();
                    // Tell the peer…
                    if let Some(v) = judge_pair(&mut sym, a, my_party.as_ref(), Some(&lead_party))? {
                        queue_symbol(db, rules, &v, &SymbolNotice { recipient: root, recipient_txn: Some(lead.txn_id), source: &from_me, kind: "ww", path: &a.path, from: &my_name(me), source_workspace: me.locator(), recipient_writes: true, min, peek, extra: &to_peer }, now)?;
                    } else if at_least(severity, min) {
                        let what = match ev.hit {
                            None => "this file".to_string(),
                            _ => fmt_range(my_range),
                        };
                        let tail = match ev.hit {
                            None => ", which you are also changing".to_string(),
                            Some(true) => format!(", overlapping your edit of {}", fmt_range(ev.range)),
                            Some(false) => ", a file you are also changing (other lines)".to_string(),
                        };
                        queue(db, rules, Candidate {
                            recipient: root, recipient_txn: Some(lead.txn_id), source: &from_me, kind: "ww", severity, path: &a.path,
                            message: format!("{}: {} just changed {what} in their uncommitted work{tail}. {todo}{to_peer}{}", a.path, my_name(me), see(&a.path)),
                            detail: json!({ "mine": range_json(ev.range), "theirs": range_json(my_range), "precision": precision, "source_workspace": me.locator() }),
                            withheld: false,
                        }, now)?;
                    }
                    // …and me.
                    if let Some(v) = judge_pair(&mut sym, a, Some(&lead_party), my_party.as_ref())? {
                        queue_symbol(db, rules, &v, &SymbolNotice { recipient: &me.root, recipient_txn: me.txn_id, source: &to_me, kind: "ww", path: &a.path, from: &lead_name, source_workspace: Some(&lead.txn_workspace.locator), recipient_writes: true, min, peek, extra: &to_me_extra }, now)?;
                    } else if at_least(severity, min) {
                        queue(db, rules, Candidate {
                            recipient: &me.root, recipient_txn: me.txn_id, source: &to_me, kind: "ww", severity, path: &a.path,
                            message: format!("{}: {lead_name} is also changing {where_} in their uncommitted work{edits}. {todo}{to_me_extra}{}", a.path, see(&a.path)),
                            detail: json!({ "mine": range_json(my_range), "theirs": range_json(ev.range), "precision": precision, "source_workspace": lead.txn_workspace.locator }),
                            withheld: false,
                        }, now)?;
                    }
                } else {
                    // A read this same call made to write the file (a shell edit reads it first): its write is judged
                    // above, and the ww it gets is the one warning of the clash.
                    if mine.iter().any(|m| m.mode == "write" && m.resource_id == a.resource_id) {
                        continue;
                    }
                    let for_me = judge_pair(&mut sym, a, Some(&lead_party), my_party.as_ref())?;
                    // Symbols decide, but a pair that lines would stay silent about is only recorded if it matters.
                    if let Some(v) = &for_me {
                        if v.relevant || ev.hit != Some(false) {
                            let w = iw(db)?;
                            queue_symbol(db, rules, v, &SymbolNotice { recipient: &me.root, recipient_txn: me.txn_id, source: &to_me, kind: "stale_read", path: &a.path, from: &lead_name, source_workspace: Some(&lead.txn_workspace.locator), recipient_writes: w, min, peek, extra: "" }, now)?;
                            continue;
                        }
                    }
                    if for_me.is_some() || ev.hit == Some(false) {
                        continue; // they changed lines I didn't read
                    }
                    let severity = if ev.hit == Some(true) {
                        if iw(db)? {
                            "high"
                        } else {
                            "medium"
                        }
                    } else {
                        "low"
                    };
                    if !at_least(severity, min) {
                        continue;
                    }
                    let what = if ev.hit == Some(true) { format!("{}, lines you just read", fmt_range(ev.range)) } else { "this file".into() };
                    queue(db, rules, Candidate {
                        recipient: &me.root, recipient_txn: me.txn_id, source: &to_me, kind: "stale_read", severity, path: &a.path,
                        message: format!("{}: {lead_name} has uncommitted changes to {what}{edits}. You don't have their change in your checkout yet; if your change depends on that code, account for theirs before integrating.{}", a.path, see(&a.path)),
                        detail: json!({ "mine": range_json(my_range), "theirs": range_json(ev.range), "precision": if ev.hit.is_none() { "file" } else { "lines" }, "source_workspace": lead.txn_workspace.locator }),
                        withheld: false,
                    }, now)?;
                }
                continue;
            }
            if a.mode == "write" {
                let Some(their_read) = their_read else { continue };
                let their_range = peer_range(their_read);
                let hit = match (comparable(their_read), my_range, their_range) {
                    (true, Some(m), Some(t)) => Some(overlaps(m, t)),
                    _ => None,
                };
                let from_me = Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: a.access_id };
                if let Some(v) = judge_pair(&mut sym, a, my_party.as_ref(), Some(&party(their_read.txn_id, &their_read.txn_workspace)))? {
                    if v.relevant || hit != Some(false) {
                        let w = txn_writes(db, Some(their_read.txn_id))?;
                        queue_symbol(db, rules, &v, &SymbolNotice { recipient: root, recipient_txn: Some(their_read.txn_id), source: &from_me, kind: "stale_read", path: &a.path, from: &my_name(me), source_workspace: me.locator(), recipient_writes: w, min, peek, extra: "" }, now)?;
                    }
                    continue;
                }
                if hit == Some(false) {
                    continue; // I changed lines they never read
                }
                let severity = if hit == Some(true) {
                    if txn_writes(db, Some(their_read.txn_id))? {
                        "high"
                    } else {
                        "medium"
                    }
                } else {
                    "low"
                };
                if !at_least(severity, min) {
                    continue;
                }
                let call: Option<(Option<String>, Option<String>)> =
                    db.conn().prepare_cached("SELECT tool_name, input_json FROM call WHERE id = ?")?.query_row([my_call_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
                let (tool, input) = call.unwrap_or((None, None));
                let my_snippet = change_snippet(tool.as_deref(), input.as_deref());
                let what = if hit == Some(true) { format!("{}, lines you read ({})", fmt_range(my_range), fmt_range(their_range)) } else { "this file, which you read".into() };
                let snip = if my_snippet.is_empty() { String::new() } else { format!(" ({my_snippet})") };
                queue(db, rules, Candidate {
                    recipient: root, recipient_txn: Some(their_read.txn_id), source: &from_me, kind: "stale_read", severity, path: &a.path,
                    message: format!("{}: {} just changed {what}{snip} in their uncommitted work. You don't have their change in your checkout yet; if your change depends on that code, account for their change before integrating.{}", a.path, my_name(me), see(&a.path)),
                    detail: json!({ "mine": range_json(their_range), "theirs": range_json(my_range), "precision": if hit.is_none() { "file" } else { "lines" }, "source_workspace": me.locator() }),
                    withheld: false,
                }, now)?;
            }
        }
    }
    if let (Some(s), Some(p)) = (sym.as_mut(), my_party.as_ref()) {
        // A failure here must not undo the hook's recording of the call (it runs in the same store transaction).
        let _ = caller_notices(db, policy, me, my_call_id, mine, now, s, p, peek);
        if mine.iter().any(|a| a.mode == "write") && (policy.warn.relevance == "auto" || policy.warn.relevance == "names") {
            let nc = names.get_or_insert_with(|| NamesCache::new(Common::load(db, ctx)));
            let _ = names_cross(db, policy, nc, s, me, my_call_id, mine, now, p);
        }
    }
    // Duplicate work (spec/findings.md `duplicate`): what this call wrote, against the other open works. A failure
    // here must not undo the hook's recording of the call either.
    if mine.iter().any(|a| a.mode == "write") {
        let _ = crate::dup::duplicate_notices(db, policy, me, my_call_id, now);
    }
    // Declared interest (signals.subscriptions): whatever the relevance.
    if !policy.signals.subscriptions.is_empty() && mine.iter().any(|a| a.mode == "write") {
        if let Some(p) = my_party.as_ref() {
            let mut own = None;
            let s = match sym.as_mut() {
                Some(s) => s,
                None => own.insert(LiveSymbols::new(db, Vec::<String>::new()).own(me.workspace.as_ref())),
            };
            let nc = names.get_or_insert_with(|| NamesCache::new(Common::load(db, ctx)));
            subscription_notices(db, policy, nc, s, me, my_call_id, mine, now, p)?;
        }
    }
    Ok(())
}

/// After a call of mine that wrote: a notice (kind `subscription`) for each other open work whose task or agent
/// subscribed to a path I changed, or to a word my change has (`signals.subscriptions`), with the hunks.
#[allow(clippy::too_many_arguments)]
fn subscription_notices(db: &SqliteStore, policy: &Policy, nc: &mut NamesCache, sym: &mut LiveSymbols, me: &Who, my_call_id: i64, mine: &[MyAccess], now: i64, my_party: &Party) -> StoreResult<()> {
    let peers = open_works(db, me, false)?;
    for peer in &peers {
        let task: Option<String> = db.get_txn(peer.txn_id)?.and_then(|t| t.task_key);
        let subs: Vec<&mascc_stig_core::policy::Subscription> =
            policy.signals.subscriptions.iter().filter(|s| (!s.paths.is_empty() || !s.names.is_empty()) && s.applies(task.as_deref(), peer.label.as_deref())).collect();
        if subs.is_empty() {
            continue;
        }
        let mut done: HashSet<&str> = HashSet::new();
        for a in mine.iter().filter(|a| a.mode == "write") {
            if !done.insert(a.path.as_str()) {
                continue;
            }
            let Some(ch) = nc.change(sym, a.resource_id, &a.path, my_party)? else { continue };
            let (tc, hs) = &*ch;
            if hs.is_empty() {
                continue;
            }
            // Declared interest: the change's names (an anchor without its `#`) and the words of its changed lines.
            let mut words: Vec<String> = hs.iter().flat_map(|h| h.gone.iter().chain(h.came.iter()).chain(h.kept.iter())).map(|n| n.key().trim_start_matches('#').to_string()).collect();
            for w in hs.iter().flat_map(|h| h.removed.iter().chain(h.added.iter())).flat_map(|l| mascc_stig_lang::names::words(l)) {
                if !words.contains(&w) {
                    words.push(w);
                }
            }
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let why = subs.iter().find_map(|s| {
                if s.path_matches(&a.path) {
                    Some(format!("the path {}", s.paths.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")))
                } else {
                    s.name_matches(words.iter().copied()).map(|w| format!("the name `{w}`"))
                }
            });
            let Some(why) = why else { continue };
            let shown: Vec<crate::names::ShownHunk> = hs
                .iter()
                .take(crate::names::MAX_SHOWN_HUNKS)
                .map(|h| {
                    let (header, lines) = mascc_stig_lang::names::render(h, &tc.base, crate::names::CONTEXT);
                    crate::names::ShownHunk { path: a.path.clone(), header, lines }
                })
                .collect();
            let sig = mascc_stig_core::home::sha1_hex(format!("sub\n{}\n{}", a.path, tc.now_oid).as_bytes())[..16].to_string();
            if crate::names::already(db, &peer.root, me.txn_id, &sig)? {
                continue;
            }
            let (s0, e0) = (hs.iter().map(|h| h.old_span().0).min().unwrap_or(1), hs.iter().map(|h| h.old_span().1).max().unwrap_or(1));
            let at = if s0 >= e0 { format!("line {s0}") } else { format!("lines {s0}–{e0}") };
            let from_me = Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: a.access_id };
            queue(db, &policy.rules, Candidate {
                recipient: &peer.root,
                recipient_txn: Some(peer.txn_id),
                source: &from_me,
                kind: "subscription",
                severity: "low",
                path: &a.path,
                message: format!("{}: {} changed {at} in their uncommitted work. You subscribed to {why} (signals.subscriptions).", a.path, my_name(me)),
                detail: json!({
                    "precision": "names", "relevant": true, "reason": "subscription", "source_workspace": me.locator(), "words": words,
                    "hunks": shown.iter().map(crate::names::ShownHunk::to_json).collect::<Vec<_>>(), "more_hunks": hs.len() - shown.len(), "sig": sig,
                }),
                withheld: false,
            }, now)?;
        }
    }
    Ok(())
}

/// Names for one of my accesses and one peer (its top-level session `root`) that accessed the same file: their change
/// for me, and mine for them when I wrote. False when a text is missing (judge by lines then).
#[allow(clippy::too_many_arguments)]
fn names_pair(
    db: &SqliteStore, rules: &Rules, nc: &mut NamesCache, sym: &mut LiveSymbols, me: &Who, my_call_id: i64, a: &MyAccess, root: &str, peers: &[PeerAccess], parsed: bool, my_party: &Party,
    now: i64,
) -> StoreResult<bool> {
    let theirs: Vec<&PeerAccess> = peers.iter().filter(|p| p.root == root).collect();
    let Some(latest) = theirs.last() else { return Ok(true) };
    let their_write = theirs.iter().rev().find(|p| p.mode == "write");
    // A parser drops what the structure shows cannot matter.
    let drop = |sym: &mut LiveSymbols, w: &Party, r: &Party| -> StoreResult<bool> {
        Ok(parsed && sym.judge_pair(a.resource_id, &a.path, w, r).map_err(|e| mascc_stig_store::StoreError::Other(e.to_string()))?.is_some_and(|v| !v.relevant))
    };
    let mut judged = true;
    // An identical edit in the same place: said with the ww (spec/findings.md `duplicate`).
    let same = match a.mode.as_str() {
        "write" => {
            let ws: Vec<(i64, Option<Range>)> = theirs.iter().filter(|p| p.mode == "write").map(|p| (p.access_id, None)).collect();
            crate::dup::identical_to(db, a.access_id, &ws)?
        }
        _ => None,
    };
    let extra = |v: &NamesVerdict, to_writer: bool| if v.kind == "ww" { same.map(|r| crate::dup::identical_sentence(r, to_writer)).unwrap_or_default() } else { String::new() };
    if let Some(lead) = their_write {
        let lead_party = party(lead.txn_id, &lead.txn_workspace);
        match nc.judge(sym, a.resource_id, &a.path, &lead_party, my_party, true)? {
            Judged::NoText => judged = false,
            Judged::Clear => {}
            Judged::Concerned(v) => {
                if !drop(sym, &lead_party, my_party)? {
                    let to_me = Source { session_id: lead.session_id.clone(), txn_id: Some(lead.txn_id), call_id: lead.call_id, access_id: lead.access_id };
                    let from = agent_name(lead.label.as_deref(), &lead.session_id, &lead.txn_workspace.locator, lead.branch.as_deref());
                    queue_names(db, rules, &v, &me.root, me.txn_id, &to_me, &a.path, &from, Some(&lead.txn_workspace.locator), &extra(&v, true), now)?;
                }
            }
        }
    }
    if a.mode == "write" {
        let peer_party = party(latest.txn_id, &latest.txn_workspace);
        match nc.judge(sym, a.resource_id, &a.path, my_party, &peer_party, true)? {
            Judged::NoText => judged = false,
            Judged::Clear => {}
            Judged::Concerned(v) => {
                if !drop(sym, my_party, &peer_party)? {
                    let from_me = Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: a.access_id };
                    queue_names(db, rules, &v, root, Some(latest.txn_id), &from_me, &a.path, &my_name(me), me.locator(), &extra(&v, false), now)?;
                }
            }
        }
    }
    Ok(judged)
}

/// Names across files, after a call of mine that wrote: my change to a file a peer never touched, for the peer (the
/// words of my change in lines it wrote); and each peer's changes to files I did not touch in this call, for me.
#[allow(clippy::too_many_arguments)]
fn names_cross(db: &SqliteStore, policy: &Policy, nc: &mut NamesCache, sym: &mut LiveSymbols, me: &Who, my_call_id: i64, mine: &[MyAccess], now: i64, my_party: &Party) -> StoreResult<()> {
    let names_file = |p: &str| matches!(policy.warn.mode_for(crate::symbols::usable(p)), Relevance::Names { .. }) && policy.rule_for(p).action != "record";
    let peers = open_peers(db, me)?;
    if peers.is_empty() {
        return Ok(());
    }
    let mut my_files: IndexMap<&str, (i64, i64)> = IndexMap::new();
    for a in mine.iter().filter(|a| a.mode == "write" && names_file(&a.path)) {
        my_files.insert(&a.path, (a.resource_id, a.access_id));
    }
    let touched_now: HashSet<&str> = mine.iter().map(|a| a.path.as_str()).collect();
    for peer in &peers {
        let peer_party = party(peer.txn_id, &peer.workspace);
        let peer_name = agent_name(peer.label.as_deref(), &peer.session_id, &peer.workspace.locator, peer.branch.as_deref());
        for (path, (rid, access_id)) in &my_files {
            if accessed(db, peer.txn_id, *rid)? {
                continue; // judged with the file itself (names_pair)
            }
            if let Judged::Concerned(v) = nc.judge(sym, *rid, path, my_party, &peer_party, false)? {
                let from_me = Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: *access_id };
                queue_names(db, &policy.rules, &v, &peer.root, Some(peer.txn_id), &from_me, path, &my_name(me), me.locator(), "", now)?;
            }
        }
        let Some(src) = latest_write(db, peer.txn_id)? else { continue };
        let mut files: Vec<(i64, String)> = Vec::new();
        for w in sym.store().file_writes(peer.txn_id).map_err(|e| mascc_stig_store::StoreError::Other(e.to_string()))? {
            if names_file(&w.path) && !touched_now.contains(w.path.as_str()) && !files.iter().any(|(_, p)| *p == w.path) {
                if let Some(rid) = sym.store().file_resource(&w.path).map_err(|e| mascc_stig_store::StoreError::Other(e.to_string()))? {
                    files.push((rid, w.path));
                }
            }
        }
        for (rid, path) in files.into_iter().take(40) {
            let same = me.txn_id.is_some_and(|t| accessed(db, t, rid).unwrap_or(false));
            if let Judged::Concerned(v) = nc.judge(sym, rid, &path, &peer_party, my_party, same)? {
                queue_names(db, &policy.rules, &v, &me.root, me.txn_id, &src, &path, &peer_name, Some(&peer.workspace.locator), "", now)?;
            }
        }
    }
    Ok(())
}

/// A message with a sentence added at the end of its first line.
fn first_line_with(mut message: String, extra: &str) -> String {
    match message.find('\n') {
        Some(i) => message.insert_str(i, extra),
        None => message.push_str(extra),
    }
    message
}

/// Did a transaction read or write the resource?
fn accessed(db: &SqliteStore, txn_id: i64, resource_id: i64) -> StoreResult<bool> {
    Ok(db.one::<i64>("SELECT 1 FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.resource_id = ? AND a.mode IN ('read', 'write') LIMIT 1", params![txn_id, resource_id])?.is_some())
}

/// Queue a names warning, unless the same one (its signature) was queued for the recipient before.
#[allow(clippy::too_many_arguments)]
fn queue_names(db: &SqliteStore, rules: &Rules, v: &NamesVerdict, recipient: &str, recipient_txn: Option<i64>, source: &Source, path: &str, from: &str, source_ws: Option<&str>, extra: &str, now: i64) -> StoreResult<()> {
    if crate::names::already(db, recipient, source.txn_id, &v.sig)? {
        return Ok(());
    }
    queue(db, rules, Candidate {
        recipient,
        recipient_txn,
        source,
        kind: v.kind,
        severity: v.severity,
        path,
        message: first_line_with(crate::names::message(path, from, v), extra),
        detail: crate::names::detail(v, source_ws),
        withheld: false,
    }, now)
}

pub(crate) struct OpenPeer {
    pub(crate) txn_id: i64,
    pub(crate) workspace: Workspace,
    pub(crate) branch: Option<String>,
    pub(crate) session_id: String,
    pub(crate) root: String,
    pub(crate) label: Option<String>,
}

/// Other agents' open works in other workspaces that wrote something.
fn open_peers(db: &SqliteStore, me: &Who) -> StoreResult<Vec<OpenPeer>> {
    open_works(db, me, true)
}

/// Other agents' open works in other workspaces (`writers`: only those that wrote something).
pub(crate) fn open_works(db: &SqliteStore, me: &Who, writers: bool) -> StoreResult<Vec<OpenPeer>> {
    let mode = if writers { "a.mode = 'write'" } else { "a.mode IN ('read', 'write')" };
    let list = rows(
        db,
        &format!("SELECT t.id, t.workspace_id, t.repository, t.kind, t.machine, t.locator, t.branch,
            (SELECT c.session_id FROM call c WHERE c.txn_id = t.id AND c.session_id IS NOT NULL ORDER BY c.id DESC LIMIT 1)
          FROM txn_workspace t WHERE t.status = 'open' AND t.id != ? AND t.workspace_id != ?
            AND EXISTS (SELECT 1 FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = t.id AND {mode})"),
        params![me.txn_id.unwrap_or(-1), me.workspace.as_ref().map(|w| w.id.as_str()).unwrap_or("")],
        |r| Ok((r.get::<_, i64>(0)?, workspace_at(r, 1)?, r.get::<_, Option<String>>(6)?, r.get::<_, Option<String>>(7)?)),
    )?;
    let mut out = Vec::new();
    for (txn_id, workspace, branch, sid) in list {
        let Some(sid) = sid else { continue };
        let root = root_of(db, &sid)?;
        if root == me.root {
            continue;
        }
        let label: Option<Option<String>> =
            db.one("SELECT COALESCE(s.label, ps.label) FROM session s LEFT JOIN session ps ON ps.id = s.parent_id WHERE s.id = ?", [&sid])?;
        out.push(OpenPeer { txn_id, workspace, branch, session_id: sid, root, label: label.flatten() });
    }
    Ok(out)
}

/// Files a work wrote that a parser reads (resource ids and paths).
fn written_code(db: &SqliteStore, txn_id: i64) -> StoreResult<Vec<(i64, String)>> {
    Ok(rows(
        db,
        "SELECT DISTINCT r.id, r.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo'",
        [txn_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?
    .into_iter()
    .filter(|(_, p)| crate::symbols::usable(p))
    .collect())
}

/// A work's latest write: what a notice about it points to.
fn latest_write(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<Source>> {
    Ok(db
        .conn()
        .prepare_cached(
            "SELECT c.id, a.id, c.session_id FROM access a JOIN call c ON c.id = a.call_id
              WHERE c.txn_id = ? AND a.mode = 'write' AND c.session_id IS NOT NULL ORDER BY a.id DESC LIMIT 1",
        )?
        .query_row([txn_id], |r| Ok(Source { call_id: r.get(0)?, access_id: r.get(1)?, session_id: r.get(2)?, txn_id: Some(txn_id) }))
        .optional()?)
}

struct Side {
    txn_id: i64,
    workspace: Workspace,
    root: String,
    name: String,
    source: Source,
}

/// The second lander, while both works are open (see src/live.ts callerNotices): a function changed in one work and
/// new calls of it, in another work, that use the old form. Runs after each of my writes, for both sides.
#[allow(clippy::too_many_arguments)]
fn caller_notices(db: &SqliteStore, policy: &Policy, me: &Who, my_call_id: i64, mine: &[MyAccess], now: i64, sym: &mut LiveSymbols, my_party: &Party, peek: bool) -> StoreResult<()> {
    // write_skew in the outgoing direction at "off": not computed.
    if !direction_on(&policy.rules, "outgoing") {
        return Ok(());
    }
    let wrote: Vec<&MyAccess> = mine.iter().filter(|a| a.mode == "write" && crate::symbols::usable(&a.path) && policy.rule_for(&a.path).action != "record").collect();
    let Some(my_write) = wrote.last() else { return Ok(()) };
    let peers = open_peers(db, me)?;
    if peers.is_empty() {
        return Ok(());
    }
    let me_as = Side {
        txn_id: my_party.txn_id,
        workspace: my_party.workspace.clone(),
        root: me.root.clone(),
        name: my_name(me),
        source: Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: my_write.access_id },
    };
    let mut files: IndexMap<&str, i64> = IndexMap::new();
    for a in &wrote {
        files.insert(&a.path, a.resource_id);
    }
    for peer in &peers {
        let Some(w) = latest_write(db, peer.txn_id)? else { continue };
        let peer_as = Side {
            txn_id: peer.txn_id,
            workspace: peer.workspace.clone(),
            root: peer.root.clone(),
            name: agent_name(peer.label.as_deref(), &peer.session_id, &peer.workspace.locator, peer.branch.as_deref()),
            source: w,
        };
        // I changed a function; the peer's new calls use it.
        for (p, rid) in &files {
            pair_callers(db, &policy.rules, sym, *rid, p, &me_as, &peer_as, now, peek)?;
        }
        // The peer changes a function; my new calls use it.
        for (rid, p) in written_code(db, peer.txn_id)? {
            pair_callers(db, &policy.rules, sym, rid, &p, &peer_as, &me_as, now, peek)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn pair_callers(db: &SqliteStore, rules: &Rules, sym: &mut LiveSymbols, def_rid: i64, def_path: &str, changer: &Side, caller: &Side, now: i64, peek: bool) -> StoreResult<()> {
    let Some(ch) = sym.change_of(def_rid, def_path, &party(changer.txn_id, &changer.workspace))? else { return Ok(()) };
    let callees = callee_changes(def_path, &ch.changes);
    if callees.is_empty() {
        return Ok(());
    }
    let written = mascc_stig_check::si::written_lines_of(db, caller.txn_id).map_err(|e| mascc_stig_store::StoreError::Other(e.to_string()))?;
    let caller_party = party(caller.txn_id, &caller.workspace);
    for callee in &callees {
        let mut sites: Vec<CallSite> = Vec::new();
        for (p, ws) in &written.lines {
            if p == def_path || !crate::symbols::usable(p) {
                continue;
            }
            let Some(text) = sym.file_text(&caller_party, p) else { continue };
            if !text.contains(&callee.name) {
                continue;
            }
            // Only the caller's own lines: calls its snapshot already had are the changer's to update.
            let base = sym.base_of(&caller_party, p)?.unwrap_or_default();
            let had: HashSet<&str> = base.split('\n').map(mascc_stig_lang::js::trim).collect();
            let own: HashSet<&str> = ws.iter().map(|x| x.line.as_str()).filter(|l| !had.contains(l)).collect();
            let mut nos = HashSet::new();
            for (i, l) in text.split('\n').enumerate() {
                if own.contains(mascc_stig_lang::js::trim(l)) {
                    nos.insert(i + 1);
                }
            }
            sites.extend(
                call_sites(p, &text, callee, &[Some(&ch.base), Some(&ch.now_text)], Some(&nos)).into_iter().filter(|s| s.form == Form::Old || s.form == Form::Returns),
            );
        }
        if sites.is_empty() {
            continue;
        }
        // The changer: told once per set of calls (a new call of the old form is news; the same ones again are not).
        let coalesce = format!("live:write_skew_outgoing:{}:{}:{def_path}", changer.root, caller.txn_id);
        let mut told: HashSet<String> = HashSet::new();
        for d in rows(db, "SELECT detail_json FROM notification WHERE coalesce_key = ?", [&coalesce], |r| r.get::<_, Option<String>>(0))? {
            let Ok(v) = serde_json::from_str::<Value>(d.as_deref().unwrap_or("{}")) else { continue };
            if let Some(cs) = v.get("callers").and_then(Value::as_array) {
                for c in cs {
                    if c.get("symbol").and_then(Value::as_str) == Some(callee.name.as_str()) {
                        told.insert(format!("{}\t{}", c.get("path").and_then(Value::as_str).unwrap_or(""), c.get("text").and_then(Value::as_str).unwrap_or("")));
                    }
                }
            }
        }
        if !sites.iter().all(|s| told.contains(&format!("{}\t{}", s.path, s.text))) {
            let n = sites.len();
            let why = if n == 1 && !sites[0].why.is_empty() { format!(" (it {})", sites[0].why) } else { String::new() };
            let list: Vec<(String, usize)> = sites.iter().map(|s| (s.path.clone(), s.line)).collect();
            let name = &callee.name;
            queue(db, rules, Candidate {
                recipient: &changer.root, recipient_txn: Some(changer.txn_id), source: &caller.source, kind: "write_skew", severity: "high", path: def_path,
                message: format!(
                    "{def_path}: {} calls {name} in {} (not landed yet) the old way{why}; your change to {name} (you {}) breaks {} unless one of you adapts. Keep {name} compatible, or update {} when their work lands.",
                    caller.name, site_list(&list, 3), change_words(callee), if n == 1 { "it" } else { "them" }, if n == 1 { "that call" } else { "those calls" }
                ),
                detail: json!({
                    "precision": "symbol", "relevant": true, "reason": "callers", "direction": "outgoing", "symbol": name, "source_workspace": caller.workspace.locator,
                    "callers": sites.iter().map(|s| json!({ "path": s.path, "line": s.line, "text": s.text, "symbol": name })).collect::<Vec<_>>(),
                }),
                withheld: false,
            }, now)?;
        }
        // The caller, as today, unless it was already told about the changer's work on this file.
        let already = db.one::<i64>("SELECT 1 FROM notification WHERE recipient_txn = ? AND source_txn = ? AND path = ? LIMIT 1", params![caller.txn_id, changer.txn_id, def_path])?;
        if already.is_none() {
            let at = &sites[0];
            let v = Verdict {
                relevant: true,
                reason: Some(Reason::Calls),
                changes: vec![callee.change.clone()],
                lead: Some(callee.change.clone()),
                where_: Some(UseWhere { path: at.path.clone(), range: Some([at.line, at.line]) }),
                writer: Some(Writer { oid: ch.now_oid.clone(), text: ch.now_text.clone() }),
            };
            queue_symbol(db, rules, &v, &SymbolNotice {
                recipient: &caller.root, recipient_txn: Some(caller.txn_id), source: &changer.source, kind: "stale_read", path: def_path, from: &changer.name,
                source_workspace: Some(&changer.workspace.locator), recipient_writes: true, min: "high", peek, extra: "",
            }, now)?;
        }
    }
    Ok(())
}

/// Notices between two agents in the same checkout (see src/live.ts sharedNotices).
#[allow(clippy::too_many_arguments)]
fn shared_notices(
    db: &SqliteStore, rules: &Rules, me: &Who, my_call_id: i64, a: &MyAccess, my_range: Option<Range>, root: &str, their_writes: &[&PeerAccess], their_read: Option<&PeerAccess>, min: &str,
    now: i64,
) -> StoreResult<()> {
    if a.mode != "write" {
        return Ok(());
    }
    let from_me = Source { session_id: me.session_id.clone(), txn_id: me.txn_id, call_id: my_call_id, access_id: a.access_id };
    let here = me.locator().map(posix::basename).unwrap_or_else(|| "this checkout".into());
    if let Some(lead) = their_writes.last() {
        let their_range = peer_range(lead);
        if at_least("high", min) {
            queue(db, rules, Candidate {
                recipient: root, recipient_txn: Some(lead.txn_id), source: &from_me, kind: "ww", severity: "high", path: &a.path,
                message: format!("{}: {} just changed {} of this file in this same checkout ({here}), and you changed it too. You share the files, so your edits can overwrite each other: re-read the file before you change it again, and coordinate.", a.path, agent_word(me.label.as_deref(), &me.session_id), fmt_range(my_range)),
                detail: json!({ "mine": range_json(their_range), "theirs": range_json(my_range), "precision": "file", "shared": true, "source_workspace": me.locator() }),
                withheld: false,
            }, now)?;
            let src = Source { session_id: lead.session_id.clone(), txn_id: Some(lead.txn_id), call_id: lead.call_id, access_id: lead.access_id };
            queue(db, rules, Candidate {
                recipient: &me.root, recipient_txn: me.txn_id, source: &src, kind: "ww", severity: "high", path: &a.path,
                message: format!("{}: {} is also changing this file in this same checkout ({here}; they changed {}). You share the files, so your edits can overwrite each other: re-read the file before you change it again, and coordinate.", a.path, agent_word(lead.label.as_deref(), &lead.session_id), fmt_range(their_range)),
                detail: json!({ "mine": range_json(my_range), "theirs": range_json(their_range), "precision": "file", "shared": true, "source_workspace": me.locator() }),
                withheld: false,
            }, now)?;
        }
        return Ok(());
    }
    let Some(their_read) = their_read else { return Ok(()) };
    let severity = if txn_writes(db, Some(their_read.txn_id))? { "high" } else { "medium" };
    if !at_least(severity, min) {
        return Ok(());
    }
    queue(db, rules, Candidate {
        recipient: root, recipient_txn: Some(their_read.txn_id), source: &from_me, kind: "stale_read", severity, path: &a.path,
        message: format!("{}: {} just changed {} of this file in this same checkout ({here}), after you read it. Re-read it before you rely on it or change it.", a.path, agent_word(me.label.as_deref(), &me.session_id), fmt_range(my_range)),
        detail: json!({ "mine": range_json(peer_range(their_read)), "theirs": range_json(my_range), "precision": "file", "shared": true, "source_workspace": me.locator() }),
        withheld: false,
    }, now)
}

fn lines_text(r: Option<[usize; 2]>) -> String {
    match r {
        None => String::new(),
        Some([a, b]) if a == b => format!(" line {a}"),
        Some([a, b]) => format!(" lines {a}–{b}"),
    }
}

/// "changed the signature of h0 (added a parameter: y); changed the body of h1; and 2 more changes"
fn list_changes(v: &Verdict) -> String {
    let texts: Vec<&str> = v.changes.iter().map(|c| c.text.as_str()).collect();
    let mut shown: Vec<String> = texts.iter().take(3).map(|s| s.to_string()).collect();
    let more = texts.len() - shown.len();
    if more > 0 {
        shown.push(format!("{more} more {}", if more == 1 { "change" } else { "changes" }));
    }
    match shown.len() {
        0 => "changed this file".into(),
        1 => shown.remove(0),
        n => format!("{}; and {}", shown[..n - 1].join("; "), shown[n - 1]),
    }
}

/// The longest warning: one must fit in a delivery (MAX_CONTEXT_CHARS) with its header.
pub const MAX_MESSAGE_CHARS: usize = 1400;
const MAX_CODE_LINE: usize = 100;

/// One line of code for a warning, in backticks; None when it doesn't fit on a short line.
pub fn code_line(s: &str) -> Option<String> {
    let t = norm(s);
    (!t.is_empty() && utf16_len(&t) <= MAX_CODE_LINE && !t.contains('`')).then(|| format!("`{t}`"))
}

/// The sentence that ends a warning (warn.uncommitted): how to see the other agent's current code.
pub fn peek_sentence(target: &str) -> String {
    format!("See their current code: `mascc diff --uncommitted {target}`")
}

/// The peer's code a warning showed for one symbol, kept in the notification's detail (`shown`).
#[derive(Debug, Clone, PartialEq)]
pub struct ShownCode {
    pub symbol: String,
    pub name: String,
    pub sig: String,
    pub returns: String,
    pub lines: Option<[usize; 2]>,
    pub version: Option<String>,
    pub differs: bool,
}

impl ShownCode {
    pub fn to_json(&self) -> Value {
        json!({
            "symbol": self.symbol, "name": self.name, "sig": self.sig, "returns": self.returns,
            "lines": self.lines.map(|[a, b]| json!([a, b])).unwrap_or(Value::Null), "version": self.version, "differs": self.differs,
        })
    }

    pub fn from_json(v: &Value) -> Option<ShownCode> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        Some(ShownCode {
            symbol: s("symbol")?,
            name: s("name").unwrap_or_default(),
            sig: s("sig").unwrap_or_default(),
            returns: s("returns").unwrap_or_default(),
            lines: v.get("lines").and_then(Value::as_array).and_then(|a| Some([a.first()?.as_u64()? as usize, a.get(1)?.as_u64()? as usize])),
            version: s("version"),
            differs: v.get("differs").and_then(Value::as_bool).unwrap_or(false),
        })
    }
}

/// The lead change of a warning that shows code: what code_warning needs of a SymbolChange.
#[derive(Debug, Clone)]
pub struct Lead<'a> {
    pub kind: ChangeKind,
    pub status: Status,
    pub qualname: &'a str,
    pub renamed_to: Option<&'a str>,
    pub sig: Option<&'a str>,
    pub returns: Option<&'a str>,
    pub diff: Option<&'a [String]>,
}

impl<'a> Lead<'a> {
    pub fn of(c: &'a SymbolChange) -> Lead<'a> {
        Lead {
            kind: c.kind,
            status: c.status,
            qualname: &c.qualname,
            renamed_to: c.renamed_to.as_deref(),
            sig: c.now.as_ref().map(|n| n.sig.as_str()),
            returns: c.now.as_ref().and_then(|n| n.returns.as_deref()),
            diff: c.now.as_ref().and_then(|n| n.diff.as_deref()),
        }
    }
}

/// A warning about a definition the recipient depends on, with the writer's new code (src/live.ts withCode).
pub fn with_code(message: &str, lead: Option<&Lead>, file: &str, peek: bool) -> String {
    code_warning(message, lead, file, peek).0
}

/// with_code, and whether the text shows any code lines (`Now:`, `Returns:` or `Diff:`).
pub fn code_warning(message: &str, lead: Option<&Lead>, file: &str, peek: bool) -> (String, bool) {
    let has_now = lead.filter(|l| !matches!(l.kind, ChangeKind::Module | ChangeKind::Import | ChangeKind::Export)).filter(|l| l.sig.is_some());
    let sig = has_now.and_then(|l| code_line(l.sig.unwrap_or("")));
    let ret = has_now.and_then(|l| l.returns).filter(|r| !r.is_empty()).and_then(|r| code_line(&r.split('\n').collect::<Vec<_>>().join("; ")));
    let diff = has_now.and_then(|l| l.diff).filter(|d| d.iter().all(|l| utf16_len(l) <= MAX_CODE_LINE));
    let target = match lead {
        // `path:symbol`: a name alone may be another file's symbol, or a branch's name (`main`).
        Some(l) if l.kind != ChangeKind::Module && (l.status != Status::Removed || l.renamed_to.is_some()) => format!("{file}:{}", l.renamed_to.unwrap_or(l.qualname)),
        _ => file.to_string(),
    };
    let tail: Vec<String> = if peek { vec![format!("  {}", peek_sentence(&target))] } else { vec![] };
    let build = |with_diff: bool, with_returns: bool| {
        let mut v = vec![message.to_string()];
        if let Some(s) = &sig {
            v.push(format!("  Now: {s}"));
        }
        if let (Some(r), true) = (&ret, with_returns) {
            v.push(format!("  Returns: {r}"));
        }
        if let (Some(d), true) = (diff, with_diff) {
            v.push("  Diff:".into());
            v.extend(d.iter().map(|l| format!("    {l}")));
        }
        v.extend(tail.iter().cloned());
        v.join("\n")
    };
    for (d, r) in [(true, true), (false, true), (false, false)] {
        let text = build(d, r);
        if utf16_len(&text) <= MAX_MESSAGE_CHARS {
            let code = sig.is_some() || (ret.is_some() && r) || (diff.is_some() && d);
            return (text, code);
        }
    }
    let mut v = vec![message.to_string()];
    v.extend(tail);
    (v.join("\n"), false)
}

struct SymbolNotice<'a> {
    recipient: &'a str,
    recipient_txn: Option<i64>,
    source: &'a Source,
    kind: &'a str,
    path: &'a str,
    from: &'a str,
    source_workspace: Option<&'a str>,
    recipient_writes: bool,
    min: &'a str,
    peek: bool,
    /// A sentence added to the first line (an identical edit's).
    extra: &'a str,
}

fn reason_str(r: Option<Reason>) -> Value {
    match r {
        None => Value::Null,
        Some(Reason::Reads) => json!("reads"),
        Some(Reason::Calls) => json!("calls"),
        Some(Reason::Both) => json!("both"),
    }
}

fn status_str(s: Status) -> &'static str {
    match s {
        Status::Changed => "changed",
        Status::Removed => "removed",
        Status::Added => "added",
    }
}

/// Queue a notice judged by symbols: relevant ones as usual, the others recorded but withheld (detail.relevant false).
fn queue_symbol(db: &SqliteStore, rules: &Rules, v: &Verdict, o: &SymbolNotice<'_>, now: i64) -> StoreResult<()> {
    if v.changes.is_empty() {
        return Ok(()); // their writes changed nothing a parser sees (whitespace, comments)
    }
    let head = format!("{}: {} {} in their uncommitted work.", o.path, o.from, list_changes(v));
    let name = match &v.lead {
        Some(l) if l.status == Status::Removed || l.kind == ChangeKind::Import || l.kind == ChangeKind::Export => l.name.clone(),
        Some(l) => l.qualname.clone(),
        None => String::new(),
    };
    let strong = o.kind == "ww" || o.recipient_writes;
    let (mut message, severity) = if !v.relevant {
        (format!("{head} Nothing you read, call or changed depends on it."), "low")
    } else if v.reason == Some(Reason::Both) {
        if v.lead.as_ref().is_some_and(|l| l.kind == ChangeKind::Module) {
            (format!("{head} You are also changing top-level code near there. {WW_TODO}"), "high")
        } else {
            (format!("{head} You are also changing {name}. {WW_TODO}"), "high")
        }
    } else if v.reason == Some(Reason::Calls) {
        let w = v.where_.as_ref();
        (
            format!("{head} You call {name} in {}{}; account for their change before integrating.", w.map(|w| w.path.as_str()).unwrap_or("undefined"), lines_text(w.and_then(|w| w.range))),
            if strong { "high" } else { "medium" },
        )
    } else {
        (format!("{head} You read {name}, and you don't have their change in your checkout yet. {STALE_TODO}"), if strong { "high" } else { "medium" })
    };
    if v.relevant && !at_least(severity, o.min) {
        return Ok(());
    }
    if v.relevant {
        message.push_str(o.extra);
    }
    let mut shown: Option<ShownCode> = None;
    if v.relevant {
        let advice: Vec<&str> = v.changes.iter().take(3).filter_map(|c| c.advice.as_deref()).filter(|a| !a.is_empty()).collect();
        if !advice.is_empty() {
            message = format!("{message} {}", advice.join(" "));
        }
        let lead = v.lead.as_ref().map(Lead::of);
        let (text, code) = code_warning(&message, lead.as_ref(), o.path, o.peek);
        message = text;
        // The code shown is the writer's version of the symbol: with warn.uncommitted, delivering it records a peek.
        if code && o.peek {
            shown = shown_code(v, o.path);
        }
    }
    let mut detail = Map::new();
    detail.insert("precision".into(), json!("symbol"));
    detail.insert("relevant".into(), json!(v.relevant));
    detail.insert("reason".into(), reason_str(v.reason));
    detail.insert("source_workspace".into(), json!(o.source_workspace));
    detail.insert(
        "changes".into(),
        Value::Array(
            v.changes
                .iter()
                .map(|c| json!({ "symbol": c.qualname, "status": status_str(c.status), "facets": serde_json::to_value(&c.facets).unwrap_or(json!([])), "contract": c.contract }))
                .collect(),
        ),
    );
    if let Some(w) = &v.where_ {
        detail.insert("use".into(), json!({ "path": w.path, "range": w.range.map(|[a, b]| json!([a, b])).unwrap_or(Value::Null) }));
    }
    if let Some(s) = &shown {
        detail.insert("shown".into(), s.to_json());
    }
    queue(db, rules, Candidate {
        recipient: o.recipient,
        recipient_txn: o.recipient_txn,
        source: o.source,
        kind: o.kind,
        severity,
        path: o.path,
        message,
        detail: Value::Object(detail),
        withheld: !v.relevant,
    }, now)
}

/// The writer's version of the symbol a warning shows code for (its lead), from the file the verdict judged.
fn shown_code(v: &Verdict, file: &str) -> Option<ShownCode> {
    let lead = v.lead.as_ref()?;
    let writer = v.writer.as_ref()?;
    let lang = lang_for(file)?;
    let cs = contracts(&writer.text, lang)?;
    let c = cs.get(lead.renamed_to.as_deref().unwrap_or(&lead.qualname))?;
    Some(ShownCode {
        symbol: c.qualname.clone(),
        name: c.name.clone(),
        sig: c.sig.clone(),
        returns: c.returns.clone(),
        lines: Some(c.range),
        version: Some(writer.oid.clone()),
        differs: lead.contract,
    })
}

struct Assessment<'p> {
    /// Some(true): some write overlaps my range; None: some write not comparable (file-level); Some(false): all disjoint.
    hit: Option<bool>,
    range: Option<Range>,
    lead: &'p PeerAccess,
    snippets: Vec<String>,
}

fn assess<'p>(my_range: Option<Range>, writes: &[&'p PeerAccess], comparable: &dyn Fn(&PeerAccess) -> bool) -> Assessment<'p> {
    let (mut overlapping, mut file_level, mut disjoint): (Vec<&PeerAccess>, Vec<&PeerAccess>, Vec<&PeerAccess>) = (vec![], vec![], vec![]);
    for &w in writes {
        match (my_range, peer_range(w)) {
            (Some(m), Some(r)) if comparable(w) => {
                if overlaps(m, r) {
                    overlapping.push(w)
                } else {
                    disjoint.push(w)
                }
            }
            _ => file_level.push(w),
        }
    }
    let span_of = |ws: &[&PeerAccess]| -> Option<Range> {
        let rs: Vec<Range> = ws.iter().filter_map(|w| peer_range(w)).collect();
        if rs.is_empty() {
            return None;
        }
        Some((rs.iter().map(|r| r.0).min().unwrap_or(0), rs.iter().map(|r| r.1).max().unwrap_or(0)))
    };
    let hit = if !overlapping.is_empty() {
        Some(true)
    } else if !file_level.is_empty() {
        None
    } else {
        Some(false)
    };
    let mut ordered: Vec<&PeerAccess> = overlapping.clone();
    ordered.extend(file_level.iter().rev());
    ordered.extend(disjoint.iter());
    let mut seen = IndexSet::new();
    for w in &ordered {
        let s = change_snippet(w.tool_name.as_deref(), w.input_json.as_deref());
        if !s.is_empty() {
            seen.insert(s);
        }
    }
    let snippets: Vec<String> = seen.into_iter().take(3).collect();
    let range = if hit == Some(true) { span_of(&overlapping) } else { span_of(&disjoint) };
    let lead = overlapping.first().copied().unwrap_or_else(|| writes[writes.len() - 1]);
    Assessment { hit, range, lead, snippets }
}

pub const HEADER: &str = "[mascc] Warnings about parallel work in this repository:";

/// The first line of a block of `n` warnings: how many follow ([`HEADER`] when none does, only a line about held ones).
pub fn header(n: usize) -> String {
    match n {
        0 => HEADER.to_string(),
        1 => "[mascc] 1 warning about parallel work in this repository:".to_string(),
        n => format!("[mascc] {n} warnings about parallel work in this repository:"),
    }
}
const MAX_CONTEXT_CHARS: usize = 1800;

/// Pending notices for a session (and its subagents' root), formatted for additionalContext; marks them delivered.
pub fn deliver_notices(db: &SqliteStore, policy: &Policy, session_id: &str, call_id: Option<i64>, now: i64) -> StoreResult<Option<String>> {
    Ok(take_notices(db, policy, session_id, call_id, now, false, &TakeOptions::default())?.map(|d| format_notices(&d.take.iter().map(Notice::of).collect::<Vec<_>>(), d.rest)))
}

/// A notice of a finding kind whose rule (or write_skew direction) is "off" is not delivered.
fn notice_on(policy: &Policy, n: &NotificationRow) -> bool {
    if n.kind != "write_skew" {
        return rule_on(&policy.rules, &n.kind, None);
    }
    let out = n.detail_json.as_deref().is_some_and(|d| d.contains("\"direction\":\"outgoing\""));
    rule_on(&policy.rules, &n.kind, Some(if out { "outgoing" } else { "incoming" }))
}

/// What one delivery takes.
#[derive(Debug, Clone, Default)]
pub struct Selected {
    /// The warnings, most severe first, each with its delivery level and its tier class.
    pub take: Vec<NotificationRow>,
    pub levels: Vec<&'static str>,
    pub classes: Vec<&'static str>,
    /// How many more would be delivered now, and wait for the next delivery.
    pub rest: usize,
    /// How many are held because the session's interruptions reached their ceiling (`signals.budget`).
    pub over_budget: usize,
    /// The delivery is a natural break (a boundary, the end of a turn, or a request): the digest comes.
    pub at_break: bool,
}

impl Selected {
    /// Does the delivery interrupt the agent: a warning at `interrupt`, outside a natural break?
    pub fn interrupts(&self) -> bool {
        !self.at_break && self.levels.contains(&"interrupt")
    }
}

/// The pending notices one delivery takes (at most warn.max_per_delivery, within the context budget), most severe
/// first, marked delivered; and how many stay queued for the next delivery. An interrupting delivery counts toward the
/// session's ceiling (`signals.budget`; its work's, when its attach set one); one made after the turn ended was the turn's digest.
pub fn take_notices(db: &SqliteStore, policy: &Policy, session_id: &str, call_id: Option<i64>, now: i64, hold: bool, o: &TakeOptions) -> StoreResult<Option<Selected>> {
    let Some(sel) = select_with(db, policy, session_id, now, hold, o)? else { return Ok(None) };
    let ids: Vec<i64> = sel.take.iter().map(|n| n.id).collect();
    db.mark_delivered(&ids, now, call_id)?;
    let root = root_of(db, session_id)?;
    if sel.interrupts() {
        crate::signals::add_interruption(db, &crate::signals::ceiling(db, policy, &root)?.scope, now)?;
    }
    if !sel.take.is_empty() && !o.interrupt_only && crate::signals::after_turn(db, &root)? {
        crate::signals::turn_digested(db, &root)?;
    }
    Ok(Some(sel))
}

/// Is a queued notice a sync digest (`signals.sync_digest`): the one notice of a sync that brought the target in?
pub fn is_sync_digest(n: &NotificationRow) -> bool {
    n.kind == "refresh" && n.detail_json.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).is_some_and(|v| v.get("digest").and_then(Value::as_bool) == Some(true))
}

/// The pending notices one delivery would take, most severe first, and how many more wait; none is marked delivered
/// (a clone on another machine shows them from its cache, and says which it showed: [`crate::txn::Work::shown`]).
/// A pending notice that only repeats one the session was shown (`repeats`) is marked superseded instead, never shown.
pub fn select_notices(db: &SqliteStore, policy: &Policy, session_id: &str, now: i64, hold: bool) -> StoreResult<Option<(Vec<NotificationRow>, usize)>> {
    Ok(select_with(db, policy, session_id, now, hold, &TakeOptions::default())?.filter(|s| !s.take.is_empty()).map(|s| (s.take, s.rest)))
}

/// How many pending notices one delivery looks at. Recorded ones (`silent`) stay pending, so the window is wide.
const PENDING_WINDOW: i64 = 1000;

/// [`select_notices`] with the options of `signals`: delivery levels by kind or by tier (`digest` at a natural break,
/// `silent` when asked), an SDK listener's filter, and the ceiling on interruptions. None when nothing is pending; a
/// `Selected` with no warning when some are held by the ceiling. A notice moot now and recorded only is marked
/// superseded (`moot: <why>`), never shown.
pub fn select_with(db: &SqliteStore, policy: &Policy, session_id: &str, now: i64, hold: bool, o: &TakeOptions) -> StoreResult<Option<Selected>> {
    // Live warnings off: only the sync digest (signals.sync_digest) still reaches the agent.
    let digest_only = !policy.warn.enabled;
    if digest_only && !policy.signals.sync_digest {
        return Ok(None);
    }
    let root = root_of(db, session_id)?;
    let mut pending: Vec<NotificationRow> = db
        .pending_notifications(&root, PENDING_WINDOW, policy.warn.uses_symbols())?
        .into_iter()
        .filter(|n| at_least(&n.severity, "low") && notice_on(policy, n) && !((hold || o.held_after.is_some_and(|s| n.id > s)) && held_for_refresh(n.detail_json.as_deref())))
        .filter(|n| !digest_only || is_sync_digest(n))
        .collect();
    let again = repeats(db, &root, &pending)?;
    if !again.is_empty() {
        crate::refresh::mark_superseded(db, &again, now, "repeat")?;
        pending.retain(|n| !again.contains(&n.id));
    }
    if mascc_stig_core::clock::news_delay_ms() > 0 {
        let mut ready = Vec::with_capacity(pending.len());
        for n in pending {
            if !news_held(db, &n, now)? {
                ready.push(n);
            }
        }
        pending = ready;
    }
    // A natural break: a boundary (a commit, passing tests), the end of the turn, or a request.
    let at_break = o.boundary || crate::signals::after_turn(db, &root)?;
    // Delivery levels and the listener's filter (signals).
    let mut who: HashMap<Option<i64>, (Option<String>, Option<String>)> = HashMap::new();
    let mut leveled: Vec<(NotificationRow, &'static str, &'static str)> = Vec::with_capacity(pending.len());
    let mut moot: Vec<(i64, &'static str)> = Vec::new();
    let mut shared_first = false;
    for mut n in pending {
        if let Some(f) = &o.filter {
            if !f.matches_row(&n) {
                continue;
            }
        }
        if let std::collections::hash_map::Entry::Vacant(e) = who.entry(n.recipient_txn) {
            e.insert(crate::signals::recipient_of(db, &n)?);
        }
        let (task, agent) = &who[&n.recipient_txn];
        // The sync digest is delivered at the next step, whatever the delivery levels say (signals.sync_digest).
        let (mut level, tier) = if policy.signals.sync_digest && is_sync_digest(&n) {
            ("interrupt", crate::tiers::Tier { class: "sync", moot: None })
        } else {
            crate::signals::level_of(db, policy, &n, task.as_deref(), agent.as_deref())?
        };
        let mut class = tier.effective();
        if let (Some(why), "silent") = (tier.moot, level) {
            moot.push((n.id, why));
            continue;
        }
        // About the change of a work nothing was heard of for a while (spec/store.md §5.4): at most `low`.
        if class == "idle" && sev_rank(&n.severity) > sev_rank("low") {
            n.severity = "low".into();
        }
        // "Another agent is in this checkout" interrupts once: the later ones of this delivery wait for the digest.
        if class == "shared_checkout_first" {
            if shared_first && !policy.signals.names_kind(&n.kind) {
                class = "shared_checkout";
                level = policy.signals.resolve(&n.kind, class);
            }
            shared_first = true;
        }
        // An arrival note rides the answer of the read that queued it (crate::arrival): that call is its break.
        let rides = n.kind == crate::arrival::KIND && o.call.is_some() && n.source_call == o.call;
        let wanted = match level {
            "digest" => (at_break || rides) && !o.interrupt_only,
            "silent" => o.silent,
            _ => true,
        };
        if wanted {
            leveled.push((n, level, class));
        }
    }
    for (id, why) in &moot {
        crate::refresh::mark_superseded(db, &[*id], now, &format!("moot: {why}"))?;
    }
    // The ceiling on interruptions: past it, what would interrupt waits for the next natural break, except the
    // exceptions (one line says so).
    let mut over_budget = 0;
    if !at_break && !mascc_stig_core::policy::tiers_off() && leveled.iter().any(|(_, l, c)| *l == "interrupt" && !crate::tiers::is_exception(c)) {
        let ceiling = crate::signals::ceiling(db, policy, &root)?;
        if ceiling.per_hour > 0 && crate::signals::interruptions(db, &ceiling.scope, now)?.len() as i64 >= ceiling.per_hour {
            let before = leveled.len();
            leveled.retain(|(_, l, c)| *l != "interrupt" || crate::tiers::is_exception(c));
            over_budget = before - leveled.len();
        }
    }
    if leveled.is_empty() {
        return Ok((over_budget > 0).then(|| Selected { over_budget, at_break, ..Selected::default() }));
    }
    // Most severe first; arrival notes after every warning, so that one never takes a warning's place.
    let arrival = |n: &NotificationRow| n.kind == crate::arrival::KIND;
    leveled.sort_by(|a, b| arrival(&a.0).cmp(&arrival(&b.0)).then(sev_rank(&b.0.severity).cmp(&sev_rank(&a.0.severity))).then(a.0.id.cmp(&b.0.id)));
    let mut sel = Selected { over_budget, at_break, ..Selected::default() };
    let mut size = utf16_len(HEADER);
    let max = usize::try_from(policy.warn.max_per_delivery).unwrap_or(0);
    let total = leveled.len();
    // Several stale reads of what the work only read are one message (crate::txn consolidate): together they take one
    // place, so that all of them come at once instead of a few per delivery.
    let grouped = !mascc_stig_core::policy::tiers_off() && leveled.iter().filter(|(n, _, c)| groups_stale(&n.kind, c, &n.message)).count() >= STALE_GROUP_MIN;
    // Once full, only the rest of a group already placed is taken.
    let (mut messages, mut full, mut group_placed) = (0, false, false);
    for (n, level, class) in leveled {
        let member = grouped && groups_stale(&n.kind, class, &n.message);
        if !(member && group_placed) {
            if full || messages >= max {
                full = true;
                continue;
            }
            let line = if member { STALE_GROUP_CHARS } else { utf16_len(&notice_line(&Notice::of(&n))) + 1 };
            if size + line > MAX_CONTEXT_CHARS && messages > 0 {
                full = true;
                continue;
            }
            size += line;
            messages += 1;
            group_placed |= member;
        }
        sel.take.push(n);
        sel.levels.push(level);
        sel.classes.push(class);
    }
    sel.rest = total - sel.take.len();
    Ok(Some(sel))
}

/// How many stale reads of what the work only read, at one delivery, are one message (spec/hooks.md "Warning
/// delivery").
pub const STALE_GROUP_MIN: usize = 3;
/// What one message of grouped stale reads is counted as, in the delivery's size limit.
const STALE_GROUP_CHARS: usize = 320;

/// Is a queued warning a stale read of what the work only read (tier class `stale_read`: the work's code does not use
/// what changed, and it does not stop its landing), one of those that are grouped when there are several?
pub fn groups_stale(kind: &str, class: &str, message: &str) -> bool {
    kind == "stale_read" && class == "stale_read" && !crate::tiers::rests_on_change(message)
}

/// The pending notices (`pending`, in id order) that only repeat what session `root` was already told: the same text
/// from the same source, shown to it before (not superseded), or earlier in `pending`. Text is what the agent reads,
/// so a repeat tells it nothing new: a live warning shown when it read a function and queued again, word for word,
/// when it wrote that file, or a landed one queued again for its next transaction. Not shown again; the finding stays
/// in `mascc check` and in the landing check. Warnings about the agent's own work (OWN_KINDS: a sync, a checkpoint, a
/// landing's result) are each a new event, and always shown.
fn repeats(db: &SqliteStore, root: &str, pending: &[NotificationRow]) -> StoreResult<Vec<i64>> {
    let mut st = db.conn().prepare_cached(
        "SELECT 1 FROM notification WHERE recipient_session = ? AND delivered_at IS NOT NULL AND source_session IS ? AND message = ?
           AND json_extract(detail_json, '$.superseded') IS NULL LIMIT 1",
    )?;
    let mut out = Vec::new();
    let mut batch: HashSet<(Option<&str>, &str)> = HashSet::new();
    for n in pending.iter().filter(|n| !OWN_KINDS.contains(&n.kind.as_str())) {
        let key = (n.source_session.as_deref(), n.message.as_str());
        if !batch.insert(key) || st.exists(params![root, n.source_session, n.message])? {
            out.push(n.id);
        }
    }
    Ok(out)
}

/// Queued warnings about the agent's own work: its sync's advice, its checkpoint notes, its automatic landing's result.
/// They are never news, so `MASCC_TEST_NEWS_DELAY_MS` never holds them.
const OWN_KINDS: &[&str] = &["refresh", "checkpoint", "landing"];

/// Test only (`MASCC_TEST_NEWS_DELAY_MS`, spec/hooks.md §7): is this queued warning news that is not old enough to be
/// delivered at `now`? News is a warning about another work's activity; it is delivered once `now` is at least the
/// delay after the activity: the time of the call it names as its source (a peer's write, or the write that made my
/// read stale), else the time it was queued (a landing's warnings, findings). Never held: the kinds about the agent's
/// own work (OWN_KINDS), and the findings the landing check queued for the work whose landing it was checking (queued
/// between that check's start and its end, as recorded in `commit_rec`): they are its landing's answer.
pub fn news_held(db: &SqliteStore, n: &NotificationRow, now: i64) -> StoreResult<bool> {
    let delay = mascc_stig_core::clock::news_delay_ms();
    if delay <= 0 || OWN_KINDS.contains(&n.kind.as_str()) {
        return Ok(false);
    }
    if let Some(t) = n.recipient_txn {
        let own_landing: Option<i64> =
            db.one("SELECT 1 FROM commit_rec WHERE txn_id = ? AND started_at <= ? AND finished_at >= ? LIMIT 1", params![t, n.created_at, n.created_at])?;
        if own_landing.is_some() {
            return Ok(false);
        }
    }
    let at = match n.source_call {
        Some(c) => db.one::<Option<i64>>("SELECT COALESCE(ts_post, ts_pre) FROM call WHERE id = ?", [c])?.flatten().unwrap_or(n.created_at),
        None => n.created_at,
    };
    Ok(now < at.saturating_add(delay))
}

/// Advice about a landing that waits for automation.sync auto: a delivery made before the sync is tried keeps it queued.
pub fn held_for_refresh(detail_json: Option<&str>) -> bool {
    let Some(d) = detail_json.filter(|d| d.contains("\"hold\"")) else { return false };
    serde_json::from_str::<Value>(d).ok().and_then(|v| v.get("hold").and_then(Value::as_str).map(|h| h == "refresh")).unwrap_or(false)
}

/// Notification kinds that are findings (spec/findings.md): their warnings end with the finding id.
const FINDING_IDS: &[&str] = &["ww", "stale_read", "write_skew", "phantom", "dirty_read", "read_version_mismatch", "isolation_violation", "opaque", "duplicate"];

/// What a warning line needs.
#[derive(Debug, Clone)]
pub struct Notice<'a> {
    pub severity: &'a str,
    pub message: &'a str,
    pub kind: Option<&'a str>,
    /// Lines under the message's first line (the envelope: spec/hooks.md "Warning delivery").
    pub head: Vec<String>,
    /// Lines after the message (the hunks, and what to do).
    pub extra: Vec<String>,
}

impl<'a> Notice<'a> {
    pub fn of(n: &'a NotificationRow) -> Notice<'a> {
        Notice { severity: &n.severity, message: &n.message, kind: Some(&n.kind), head: vec![], extra: vec![] }
    }
}

/// One warning: `- [<severity>] <message> [<finding id>]`, the id at the end of the warning's first line; `- <message>`
/// with an empty severity (an attached work's agent: crate::plain).
pub fn notice_line(n: &Notice) -> String {
    let line = notice_first(n);
    if n.head.is_empty() && n.extra.is_empty() {
        return line;
    }
    // The text (its code lines), then the envelope, the hunks, and last the way to see more.
    let mut lines: Vec<&str> = line.split('\n').collect();
    let see = if lines.len() > 1 && lines.last().is_some_and(|l| l.starts_with(SEE_PREFIX)) { lines.pop() } else { None };
    let mut out: Vec<&str> = lines;
    out.extend(n.head.iter().map(String::as_str));
    out.extend(n.extra.iter().map(String::as_str));
    out.extend(see);
    out.join("\n")
}

/// The line that ends a warning that shows a peer's code: how to see all of it ([`peek_sentence`]).
const SEE_PREFIX: &str = "  See their current code: ";

fn notice_first(n: &Notice) -> String {
    // An attached work's agent reads no severity and no finding id (crate::plain).
    if n.severity.is_empty() {
        return format!("- {}", n.message);
    }
    match n.kind {
        Some(k) if FINDING_IDS.contains(&k) => match n.message.find('\n') {
            None => format!("- [{}] {} [{k}]", n.severity, n.message),
            Some(i) => format!("- [{}] {} [{k}]{}", n.severity, &n.message[..i], &n.message[i..]),
        },
        _ => format!("- [{}] {}", n.severity, n.message),
    }
}

/// The block of warnings put in an agent's context (additionalContext): a header, one line per warning.
pub fn format_notices(take: &[Notice], rest: usize) -> String {
    format_with(take, rest, None)
}

/// [`format_notices`], with a last line about warnings held by the task's budget.
pub fn format_with(take: &[Notice], rest: usize, held: Option<&str>) -> String {
    let mut lines: Vec<String> = take.iter().map(notice_line).collect();
    if rest > 0 {
        lines.push(format!("- …and {rest} more (run `mascc check --live` in this workspace to see all)."));
    }
    lines.extend(held.map(str::to_string));
    format!("{}\n{}", header(take.len()), lines.join("\n"))
}

/// A lease decision on a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseDecision {
    /// "deny" | "ask".
    pub decision: &'static str,
    pub reason: String,
}

/// A lease that expired released the transaction's write locks, and they are not given back when it comes back: only
/// its writes after its last expiry (by store revision) hold a lock. Uses the alias t (txn).
const SINCE_EXPIRY: &str = "COALESCE((SELECT MAX(ex.rev) FROM txn_event ex WHERE ex.txn_id = t.id AND ex.kind = 'expire'), 0)";

struct Holder {
    session_id: String,
    root: String,
    txn_id: i64,
    txn_workspace: Workspace,
    branch: Option<String>,
    label: Option<String>,
    last_active: Option<i64>,
}

/// The holders of a write lock on `rel_path`, newest first: open transactions with a recorded write to it (since their
/// last expiry), and other agents' writes to it in flight (Pre seen, Post not yet, since `since`).
fn lease_holders(db: &SqliteStore, rel_path: &str, since: i64, workspace_of: &dyn Fn(&str) -> Option<String>) -> StoreResult<Vec<Holder>> {
    // Recorded writes by other open transactions.
    let mut holders: Vec<Holder> = rows(
        db,
        &format!(
            "SELECT c.session_id, COALESCE(s.parent_id, c.session_id), c.txn_id, t.branch, COALESCE(s.label, ps.label),
                    (SELECT MAX(COALESCE(c2.ts_post, c2.ts_pre)) FROM call c2 WHERE c2.txn_id = c.txn_id), {TXN_WS}
             FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id JOIN txn_workspace t ON t.id = c.txn_id
             LEFT JOIN session s ON s.id = c.session_id LEFT JOIN session ps ON ps.id = s.parent_id
             WHERE r.kind = 'file' AND r.scope = 'repo' AND r.path = ? AND a.mode = 'write' AND t.status = 'open' AND a.rev > {SINCE_EXPIRY}
             ORDER BY a.id DESC"
        ),
        [rel_path],
        |r| {
            Ok(Holder {
                session_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                root: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                txn_id: r.get(2)?,
                txn_workspace: workspace_at(r, 6)?,
                branch: r.get(3)?,
                label: r.get(4)?,
                last_active: r.get(5)?,
            })
        },
    )?;
    for (targets, h) in inflight_writes(db, since)? {
        if targets.iter().any(|p| workspace_of(p).as_deref() == Some(rel_path) || in_workspace(p, &h.txn_workspace).as_deref() == Some(rel_path)) {
            holders.push(h);
        }
    }
    Ok(holders)
}

/// `abs` relative to the root of `ws` (its locator), when it is inside: a path of a workspace on another machine,
/// which this machine's workspaces can't resolve.
fn in_workspace(abs: &str, ws: &Workspace) -> Option<String> {
    let rest = abs.strip_prefix(ws.locator.trim_end_matches('/'))?.strip_prefix('/')?;
    (!rest.is_empty()).then(|| rest.to_string())
}

/// Writes in flight (Pre seen, Post not yet) by agents of open transactions since `since`: the files each will write
/// (absolute, in its workspace), and who.
fn inflight_writes(db: &SqliteStore, since: i64) -> StoreResult<Vec<(Vec<String>, Holder)>> {
    let inflight = rows(
        db,
        &format!(
            "SELECT c.session_id, COALESCE(s.parent_id, c.session_id), c.txn_id, c.tool_name, c.input_json, t.branch, COALESCE(s.label, ps.label), c.ts_pre, {TXN_WS}
             FROM call c JOIN txn_workspace t ON t.id = c.txn_id LEFT JOIN session s ON s.id = c.session_id LEFT JOIN session ps ON ps.id = s.parent_id
             WHERE c.status = 'pending' AND c.ts_pre >= ? AND t.status = 'open' AND c.rev_pre > {SINCE_EXPIRY}
               AND c.tool_name IN ('Edit', 'Write', 'MultiEdit', 'NotebookEdit', 'apply_patch', 'Bash')"
        ),
        [since],
        |r| {
            Ok((
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?,
                Holder {
                    session_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    root: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    txn_id: r.get(2)?,
                    txn_workspace: workspace_at(r, 8)?,
                    branch: r.get(5)?,
                    label: r.get(6)?,
                    last_active: r.get(7)?,
                },
            ))
        },
    )?;
    Ok(inflight
        .into_iter()
        .filter_map(|(tool, input, h)| {
            let i = serde_json::from_str::<Value>(input.as_deref().unwrap_or("{}")).ok()?;
            Some((mascc_stig_lang::extract::write_targets(&tool, &i, &h.txn_workspace.locator), h))
        })
        .collect())
}

/// Is `h` an active holder (within the lock's lifetime, its workspace still there)?
/// A holder keeps its lock while it was active within the lock's TTL, or while its host holds its work (`workspace
/// hold`, spec/store.md §5.2 "Held"), and its files are there.
fn holds(db: &SqliteStore, h: &Holder, since: i64, now: i64) -> StoreResult<bool> {
    let active = h.last_active.unwrap_or(0) >= since || mascc_stig_store::lease::held(db, h.txn_id, now)?.is_some();
    Ok(active && crate::util::PeerFiles::of(&h.txn_workspace).present())
}

/// What a write to `rel_path`, locked by `h` under `rule`, is told.
fn lease_decision(db: &SqliteStore, policy: &Policy, rule: &mascc_stig_core::policy::EffectiveRule, rel_path: &str, h: &Holder, now: i64) -> StoreResult<LeaseDecision> {
    let paused = mascc_stig_store::lease::held(db, h.txn_id, now)?;
    let mins = js_round((now - h.last_active.unwrap_or(now)) as f64 / 60_000.0).max(0);
    let rule_desc = match rule.rule_index {
        None => "the default action".to_string(),
        Some(i) => format!("path rule #{i} ({})", policy.path_rules.get(i).map(|r| r.paths.join(", ")).unwrap_or_default()),
    };
    // A held work is paused, not gone: say why it is not active (its host said), not how long ago it was.
    let when = match &paused {
        Some(h) => match &h.reason {
            Some(r) => format!("paused: {r}"),
            None => "paused".to_string(),
        },
        None if mins == 0 => "last active just now".to_string(),
        None => format!("last active {mins} min ago"),
    };
    Ok(LeaseDecision {
        decision: rule.action,
        reason: format!(
            "[mascc] {rel_path} is leased by {}, which has uncommitted changes to it ({when}). The repository policy ({rule_desc}) allows one writer at a time for this path. Work on something else for now, or wait until their work is integrated; don't try to bypass this.",
            agent_name(h.label.as_deref(), &h.session_id, &h.txn_workspace.locator, h.branch.as_deref()),
        ),
    })
}

/// For write tools on paths whose policy action is deny/ask: one writer at a time. The lease is held by another agent's
/// open transaction that wrote the path, or has a write to it in flight, and was active within the lease TTL. Runs
/// inside the hook's write transaction, after this call's Pre row is inserted, so concurrent Pre hooks serialize on it.
pub fn check_lease(db: &SqliteStore, policy: &Policy, me: &Who, rel_path: &str, now: i64, workspace_of: &dyn Fn(&str) -> Option<String>) -> StoreResult<Option<LeaseDecision>> {
    let rule = policy.rule_for(rel_path);
    if rule.action != "deny" && rule.action != "ask" {
        return Ok(None);
    }
    let since = now - rule.lease_ttl_ms;
    // A transaction whose workspace is gone was abandoned: it must not keep holding leases.
    let mut holder = None;
    for h in lease_holders(db, rel_path, since, workspace_of)? {
        if h.root != me.root && (Some(h.txn_id) != me.txn_id || shared_holder(db, &h.session_id, since)?) && holds(db, &h, since, now)? {
            holder = Some(h);
            break;
        }
    }
    holder.map(|h| lease_decision(db, policy, &rule, rel_path, &h, now)).transpose()
}

/// Does the policy lock any path (a `deny` or `ask` default action or path rule)?
pub fn locks_any(policy: &Policy) -> bool {
    ["deny", "ask"].contains(&policy.default_action) || policy.path_rules.iter().any(|r| r.on_conflict.is_some_and(|a| a == "deny" || a == "ask"))
}

/// The write locks a workspace that can't ask at its write must respect (a clone on another machine, whose hook
/// answers from a cache the coordinator fills; spec/grpc.md "The forwarding process"): per path under a `deny` or
/// `ask` rule, the decision [`check_lease`] would give a writer of the workspace `ws_id`, from the newest active
/// holder outside that workspace. Sorted by path.
pub fn locks_against(db: &SqliteStore, policy: &Policy, ws_id: &str, now: i64) -> StoreResult<Vec<(String, LeaseDecision)>> {
    if !locks_any(policy) {
        return Ok(vec![]);
    }
    let longest = policy.path_rules.iter().filter_map(|r| r.lease_ttl.as_deref().and_then(mascc_stig_core::policy::parse_duration)).fold(policy.lease_ttl_ms, i64::max);
    let mut paths: std::collections::BTreeSet<String> = rows(
        db,
        &format!(
            "SELECT DISTINCT r.path FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id JOIN txn_workspace t ON t.id = c.txn_id
              WHERE r.kind = 'file' AND r.scope = 'repo' AND a.mode = 'write' AND t.status = 'open' AND t.workspace_id != ? AND a.rev > {SINCE_EXPIRY}"
        ),
        [ws_id],
        |r| r.get::<_, String>(0),
    )?
    .into_iter()
    .collect();
    for (targets, h) in inflight_writes(db, now - longest)? {
        if h.txn_workspace.id != ws_id {
            paths.extend(targets.iter().filter_map(|p| in_workspace(p, &h.txn_workspace)));
        }
    }
    let mut out = Vec::new();
    for path in paths {
        let rule = policy.rule_for(&path);
        if rule.action != "deny" && rule.action != "ask" {
            continue;
        }
        let since = now - rule.lease_ttl_ms;
        for h in lease_holders(db, &path, since, &|_| None)? {
            if h.txn_workspace.id != ws_id && holds(db, &h, since, now)? {
                out.push((path.clone(), lease_decision(db, policy, &rule, &path, &h, now)?));
                break;
            }
        }
    }
    Ok(out)
}

/// A severity as text (a convenience for callers holding mascc-stig-core's `Severity`).
pub fn severity_text(s: Severity) -> &'static str {
    s.as_str()
}

#[allow(dead_code)]
fn unused(_: HashMap<(), ()>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(notice_line(&Notice { severity: "high", message: "a: b", kind: Some("ww"), head: vec![], extra: vec![] }), "- [high] a: b [ww]");
        assert_eq!(notice_line(&Notice { severity: "high", message: "a\n  Now: x", kind: Some("stale_read"), head: vec![], extra: vec![] }), "- [high] a [stale_read]\n  Now: x");
        assert_eq!(notice_line(&Notice { severity: "low", message: "merged", kind: Some("refresh"), head: vec![], extra: vec![] }), "- [low] merged");
        // The text and its code, the envelope, the hunks, then the way to see more.
        let n = Notice { severity: "high", message: "a\n  Now: x\n  See their current code: `c`", kind: Some("ww"), head: vec!["  Their work: w.".into()], extra: vec!["  H".into()] };
        assert_eq!(notice_line(&n), "- [high] a [ww]\n  Now: x\n  Their work: w.\n  H\n  See their current code: `c`");
        assert_eq!(format_notices(&[Notice { severity: "low", message: "x", kind: None, head: vec![], extra: vec![] }], 2), format!("[mascc] 1 warning about parallel work in this repository:\n- [low] x\n- …and 2 more (run `mascc check --live` in this workspace to see all)."));
    }

    #[test]
    fn ranges_and_code() {
        assert_eq!(fmt_range(None), "the file");
        assert_eq!(fmt_range(Some((3, 2))), "before L3");
        assert_eq!(fmt_range(Some((3, 3))), "L3");
        assert_eq!(fmt_range(Some((3, 5))), "L3-5");
        assert_eq!(code_line("  def  f(x):  "), Some("`def f(x):`".into()));
        assert_eq!(code_line("a`b"), None);
        assert_eq!(code_line(&"x".repeat(101)), None);
        assert!(held_for_refresh(Some(r#"{"hold":"refresh"}"#)));
        assert!(!held_for_refresh(Some(r#"{"hold":"x"}"#)));
        assert_eq!(change_snippet(Some("Edit"), Some(r#"{"old_string":"a  b","new_string":"c"}"#)), "`a b` → `c`");
        assert_eq!(change_snippet(Some("Write"), Some(r#"{"content":"x"}"#)), "rewrote the file");
        assert_eq!(change_snippet(Some("Write"), Some(r#"{"file_path":"a.py","name":"edit"}"#)), "", "a generic write");
    }

    #[test]
    fn with_code_tail() {
        let t = with_code("m", None, "f.py", true);
        assert_eq!(t, "m\n  See their current code: `mascc diff --uncommitted f.py`");
    }
}
