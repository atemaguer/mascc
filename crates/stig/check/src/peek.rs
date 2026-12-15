//! Dependencies on other works' unlanded changes (peek's validation half): code the agent read (the SDK's `read`, or a
//! Read of the file inside the other work's workspace) or saw in a warning that showed it, judged as a dirty read
//! while that work hasn't landed, and as a stale read if it landed a different version. A look with `mascc diff
//! --uncommitted` is no dependency (looking is not depending).

use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::types::Other;
use mascc_stig_core::{Finding, Severity, TxnRow};
use mascc_stig_lang::livesymbols::contracts;
use mascc_stig_lang::parse::{lang_for, Lang};
use mascc_stig_lang::references::Resolution;
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::Store;

use crate::si::{refresh_points, written_lines_of};
use crate::{Db, Result};

/// What the agent's warnings and peek call another work: its agent, workspace and branch (mascc-stig-store's).
pub fn work_name(db: &Db, txn_id: i64) -> Result<String> {
    Ok(mascc_stig_store::lease::work_name(db, txn_id)?)
}

/// How the agent came by the code: it read the other version ('read': the SDK's `read`, a Read inside the other
/// workspace) or a warning showed it ('warning').
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeekSource {
    Read,
    Warning,
}

/// How the agent saw the code, for the landing's messages.
pub fn seen_how(sources: impl IntoIterator<Item = PeekSource>) -> &'static str {
    let s: HashSet<PeekSource> = sources.into_iter().collect();
    if s.contains(&PeekSource::Read) && s.contains(&PeekSource::Warning) {
        "you read their version, and a warning showed it"
    } else if s.contains(&PeekSource::Warning) {
        "mascc showed it to you in a warning"
    } else {
        "you read their version"
    }
}

/// The tag a dependency's finding carries in its symbols: `h0 (read)` or `h0 (warning)`.
pub fn peek_tagged(s: &str) -> bool {
    tag_source(s).is_some()
}

pub fn untag(s: &str) -> &str {
    s.strip_suffix(" (read)").or_else(|| s.strip_suffix(" (warning)")).unwrap_or(s)
}

pub fn tag_source(s: &str) -> Option<PeekSource> {
    if s.ends_with(" (read)") {
        Some(PeekSource::Read)
    } else if s.ends_with(" (warning)") {
        Some(PeekSource::Warning)
    } else {
        None
    }
}

/// A definition's interface as callers see it: its signature and returns (null: absent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub sig: String,
    pub returns: String,
}

fn shape_json(s: &str) -> Option<Shape> {
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    let o = v.as_object()?;
    Some(Shape { sig: o.get("sig")?.as_str()?.to_string(), returns: o.get("returns").and_then(|r| r.as_str()).unwrap_or("").to_string() })
}

fn describe(c: Option<&Shape>) -> String {
    match c {
        None => "nothing".into(),
        Some(c) => {
            let ret = if c.returns.is_empty() { String::new() } else { format!("; {}", c.returns.split('\n').map(|x| format!("`{x}`")).collect::<Vec<_>>().join(", ")) };
            format!("`{}`{ret}", c.sig)
        }
    }
}

/// Lines of a peeked symbol's code long enough to tell a copy from a coincidence.
const COPY_MIN_CHARS: usize = 24;

fn copied_lines(peer: Option<&str>, own: Option<&str>, file: &str, qualname: &str, written: &HashSet<String>) -> bool {
    let (Some(peer), Some(lang)) = (peer, lang_for(file)) else { return false };
    let Some(c) = contracts(peer, lang).and_then(|m| m.get(qualname).cloned()) else { return false };
    let mine: HashSet<&str> = own.unwrap_or("").split('\n').map(mascc_stig_lang::js::trim).collect();
    let lines: Vec<&str> = peer.split('\n').collect();
    let (a, b) = (c.range[0].saturating_sub(1).min(lines.len()), c.range[1].min(lines.len()));
    lines[a..b.max(a)].iter().any(|l| {
        let t = mascc_stig_lang::js::trim(l);
        t.encode_utf16().count() >= COPY_MIN_CHARS && !mine.contains(t) && written.contains(t)
    })
}

#[derive(Debug, Clone)]
struct DepRow {
    peer_txn: i64,
    path: String,
    symbol: String,
    peek_id: i64,
    contract_json: Option<String>,
    source: PeekSource,
}

fn deps_of(db: &Db, txn_id: i64) -> Result<Vec<DepRow>> {
    let mut st = db.conn().prepare_cached(
        "SELECT d.peer_txn, d.path, d.symbol, d.peek_id, d.contract_json, COALESCE(p.source, 'read') AS source FROM peek_dep d LEFT JOIN peek p ON p.id = d.peek_id WHERE d.txn_id = ? AND COALESCE(p.source, 'read') != 'command' ORDER BY d.id",
    )?;
    let rows = st.query_map(params![txn_id], |r| {
        Ok(DepRow {
            peer_txn: r.get(0)?,
            path: r.get(1)?,
            symbol: r.get(2)?,
            peek_id: r.get(3)?,
            contract_json: r.get(4)?,
            source: if r.get::<_, String>(5)? == "warning" { PeekSource::Warning } else { PeekSource::Read },
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// What dependency_findings needs to tell whether the agent fixed its code for the version that landed.
pub struct Repair<'a> {
    pub cwd: &'a str,
    /// The target's tip.
    pub target: &'a str,
    /// The lines the change adds that use the symbol (resolved), as (file, trimmed text).
    pub lines: &'a dyn Fn(&str, &str) -> Vec<(String, String)>,
}

/// The dependency findings of `txn` (see the module doc). `landed(rel)`: the target's text of a file. `sigs_covered`:
/// the read-version rule judges signature differences itself. `uses(defPath, qualname)`: whether the work's change uses
/// the symbol. `covered(peer)`: a peer the dirty-read rules already judged. `peer_form`: whether the work's code uses
/// the peer's form (None: can't tell). `added`: the trimmed lines the change adds.
#[allow(clippy::too_many_arguments)]
pub fn dependency_findings(
    db: &Db, txn: &TxnRow, target: &str, landed: &dyn Fn(&str) -> Option<String>, sigs_covered: bool, uses: &dyn Fn(&str, &str) -> Resolution,
    covered: &dyn Fn(i64) -> bool, repair: Option<&Repair>, peer_form: Option<&dyn Fn(&str, &str, &str) -> Option<bool>>,
    added: Option<&dyn Fn() -> HashSet<String>>,
) -> Result<Vec<Finding>> {
    let deps = deps_of(db, txn.id)?;
    let mut out = vec![];
    let finding = |d: &DepRow, kind: &str, message: String, severity: Severity| -> Finding {
        let mut f = Finding::new(kind, severity, txn.id, &message);
        f.path = Some(d.path.clone());
        f.precision = "symbol".into();
        f.other = Some(Other { txn_id: Some(d.peer_txn), ..Default::default() });
        f.symbols = Some(vec![format!("{} ({})", d.symbol, if d.source == PeekSource::Warning { "warning" } else { "read" })]);
        f.def_path = Some(d.path.clone());
        f
    };
    let mut added_memo: Option<HashSet<String>> = None;
    for d in &deps {
        let Some(peer) = db.get_txn(d.peer_txn)? else { continue };
        let how = uses(&d.path, &d.symbol);
        if d.source == PeekSource::Warning && (peer.status == "aborted" || covered(d.peer_txn)) {
            continue;
        }
        let who = work_name(db, d.peer_txn)?;
        let peeked = d.contract_json.as_deref().and_then(shape_json);
        let mut weak = false;
        if peer.status != "committed" {
            let text = peeked_text(db, d, &peer)?;
            let own: Option<String> =
                db.conn().query_row("SELECT own_content AS own FROM peek WHERE id = ?", params![d.peek_id], |r| r.get(0)).optional()?.flatten();
            let copied = match added {
                Some(a) => {
                    let set = added_memo.get_or_insert_with(a);
                    copied_lines(text.as_deref(), own.as_deref(), &d.path, &d.symbol, set)
                }
                None => false,
            };
            if !copied {
                if how == Resolution::No {
                    continue;
                }
                let form = match (peer_form, &text) {
                    (Some(pf), Some(t)) if !d.symbol.contains('.') => pf(&d.path, t, &d.symbol),
                    _ => None,
                };
                if form == Some(false) {
                    continue;
                }
                if form.is_none() {
                    let main_sig = match (lang_for(&d.path), landed(&d.path)) {
                        (Some(lang), Some(base)) => contracts(&base, lang).and_then(|m| m.get(&d.symbol).map(|c| c.sig.clone())),
                        _ => None,
                    };
                    weak = how != Resolution::Yes || peeked.as_ref().is_none_or(|p| Some(&p.sig) == main_sig.as_ref());
                }
            }
        } else if how == Resolution::No {
            continue;
        }
        if peer.status == "open" {
            out.push(if weak {
                finding(
                    d,
                    "dirty_read",
                    format!(
                        "{}: your code may depend on {} as {who} has it in work that hasn't landed ({}): {}; mascc can't tell which version it uses — check it works with {target}'s {}",
                        d.path,
                        d.symbol,
                        seen_how([d.source]),
                        describe(peeked.as_ref()),
                        d.symbol
                    ),
                    Severity::Low,
                )
            } else {
                finding(
                    d,
                    "dirty_read",
                    format!(
                        "{}: your code uses {} as {who} has it in work that hasn't landed ({}): {}; it can land only after theirs",
                        d.path,
                        d.symbol,
                        seen_how([d.source]),
                        describe(peeked.as_ref())
                    ),
                    Severity::High,
                )
            });
        } else if peer.status == "aborted" {
            out.push(finding(
                d,
                "dirty_read",
                format!(
                    "{}: {who} dropped its change to {}; your code {} the dropped version ({}): change it to work with {target}'s {}",
                    d.path,
                    d.symbol,
                    if weak { "may use" } else { "uses" },
                    describe(peeked.as_ref()),
                    d.symbol
                ),
                if weak { Severity::Low } else { Severity::High },
            ));
        } else {
            let lang = lang_for(&d.path);
            let text = landed(&d.path);
            let now = match (&text, lang) {
                (Some(t), Some(l)) => contracts(t, l).and_then(|m| m.get(&d.symbol).map(|c| Shape { sig: c.sig.clone(), returns: c.returns.clone() })),
                _ => None,
            };
            let sig_differs = now.as_ref().map(|n| &n.sig) != peeked.as_ref().map(|p| &p.sig);
            if !sig_differs && now.as_ref().map(|n| &n.returns) == peeked.as_ref().map(|p| &p.returns) {
                continue; // landed as peeked
            }
            if sig_differs && sigs_covered {
                continue;
            }
            if let (Some(r), Some(lang)) = (repair, lang) {
                if repaired_since(db, txn, d, lang, now.as_ref(), r)? {
                    continue;
                }
            }
            out.push(finding(
                d,
                "stale_read",
                format!(
                    "{}: {who} landed a different {} than the one mascc showed you: {target} has {}, your code uses {}; update it",
                    d.path,
                    d.symbol,
                    describe(now.as_ref()),
                    describe(peeked.as_ref())
                ),
                Severity::High,
            ));
        }
    }
    Ok(out)
}

/// A peer's text file, read through its workspace's kind: None if missing, unreadable or binary.
fn peer_text(peer: &TxnRow, rel: &str) -> Option<String> {
    let buf = crate::workspaces::content(&peer.workspace)?.read(rel).ok()??;
    if buf[..buf.len().min(8000)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The peer's file as the agent saw it: the peek's text, else the peer's file if its symbol is still as peeked.
fn peeked_text(db: &Db, d: &DepRow, peer: &TxnRow) -> Result<Option<String>> {
    let kept: Option<String> = db.conn().query_row("SELECT content FROM peek WHERE id = ?", params![d.peek_id], |r| r.get(0)).optional()?.flatten();
    if kept.is_some() {
        return Ok(kept);
    }
    let Some(lang) = lang_for(&d.path) else { return Ok(None) };
    let Some(file) = peer_text(peer, &d.path) else { return Ok(None) };
    let peeked = d.contract_json.as_deref().and_then(shape_json);
    let c = contracts(&file, lang).and_then(|m| m.get(&d.symbol).cloned());
    Ok(match (peeked, c) {
        (Some(p), Some(c)) if c.sig == p.sig && c.returns == p.returns => Some(file),
        _ => None,
    })
}

/// When the agent first observed the target's version of `d`'s symbol after the peek its dependency came from.
fn superseded_at(db: &Db, txn: &TxnRow, d: &DepRow, lang: Lang, now: Option<&Shape>, r: &Repair) -> Result<Option<i64>> {
    let since: i64 = db.conn().query_row("SELECT rev FROM peek WHERE id = ?", params![d.peek_id], |row| row.get::<_, Option<i64>>(0)).optional()?.flatten().unwrap_or(0);
    let shows = |text: Option<String>| {
        let c = text.and_then(|t| contracts(&t, lang).and_then(|m| m.get(&d.symbol).cloned()));
        c.as_ref().map(|c| &c.sig) == now.map(|n| &n.sig) && c.as_ref().map(|c| &c.returns) == now.map(|n| &n.returns)
    };
    let mut seen: Vec<i64> = vec![];
    let reads: Vec<(Option<String>, Option<String>, i64)> = {
        let mut st = db.conn().prepare_cached(
            "SELECT a.version_before AS v, c.head_commit AS head, COALESCE(c.rev_post, c.rev_pre) AS ts FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id
       WHERE c.txn_id = ? AND c.status = 'ok' AND a.mode = 'read' AND res.kind = 'file' AND res.scope = 'repo' AND res.path = ? AND COALESCE(c.rev_post, c.rev_pre) >= ?
       ORDER BY ts",
        )?;
        let rows = st.query_map(params![txn.id, d.path, since], |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, Option<i64>>(2)?.unwrap_or(0))))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (v, head, ts) in reads {
        let text = v.and_then(|v| mascc_stig_git::batch::blob(r.cwd, &v)).or_else(|| head.and_then(|h| mascc_stig_git::batch::show(r.cwd, &format!("{h}:{}", d.path))));
        if shows(text) {
            seen.push(ts);
            break;
        }
    }
    for p in refresh_points(db, txn.id, r.cwd, r.target)? {
        if p.ts >= since && shows(mascc_stig_git::batch::show(r.cwd, &format!("{}:{}", p.head, d.path))) {
            seen.push(p.ts);
            break;
        }
    }
    Ok(seen.into_iter().min())
}

/// Did the agent fix its code for the version of the symbol that landed?
fn repaired_since(db: &Db, txn: &TxnRow, d: &DepRow, lang: Lang, now: Option<&Shape>, r: &Repair) -> Result<bool> {
    let lines = (r.lines)(&d.path, &d.symbol);
    if lines.is_empty() {
        return Ok(false);
    }
    let Some(at) = superseded_at(db, txn, d, lang, now, r)? else { return Ok(false) };
    let written = written_lines_of(db, txn.id)?;
    Ok(lines.iter().all(|(p, l)| written.get(p).iter().any(|w| &w.line == l && w.ts >= at)))
}

/// "t3 (workspace wt-t3, branch t3) to land h0" for each peer a landing waits for, from its peek findings.
pub fn wait_text(db: &Db, peeks: &[Finding], wait_for: &dyn Fn(&Finding) -> Option<i64>) -> Result<String> {
    let mut by: IndexMap<i64, IndexSet<String>> = IndexMap::new();
    for f in peeks {
        let Some(id) = wait_for(f).or(f.other.as_ref().and_then(|o| o.txn_id)) else { continue };
        let e = by.entry(id).or_default();
        for s in f.symbols.iter().flatten() {
            e.insert(untag(s).to_string());
        }
    }
    let mut parts = vec![];
    for (id, syms) in by {
        parts.push(format!("{} to land {}", work_name(db, id)?, syms.into_iter().collect::<Vec<_>>().join(", ")));
    }
    Ok(parts.join("; "))
}
