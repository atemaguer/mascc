//! The resting rule: every changed line rests on the latest version of
//! each file it depends on that the agent observed before writing it (a read, or a delivered notice), else on the
//! workspace's version then. The line is valid against a target X iff, for each symbol it uses that it didn't change
//! itself, the interface it rests on agrees with X's (or the line's own use is compatible with the change: compat.rs).
//! And the dual (interface-write rule): changing an interface conflicts with uses of it that concurrent transactions
//! added and this change leaves as they were.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::{Severity, TxnRow};
use crate::gitcache::diff_hunks;
use mascc_stig_git::git::{changed_files, git_maybe, has_object, is_ancestor};
use mascc_stig_lang::callers::{call_sites, callee_changes, CalleeChange, Form};
use mascc_stig_lang::livesymbols::symbol_diff;
use mascc_stig_lang::parse::{lang_for, symbols_ready, Lang};
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs};
use mascc_stig_lang::symbols::{extract_symbols, signature_changes, SymbolKind};
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{FromRow, Store};

use crate::compat::{class_key, judge_use, severity_of, ResolvedUse, UseJudgement, Verdict};
use crate::si::{txn_change, written_lines_of, WrittenLine, WrittenLines};
use crate::symbolic::{footprint_of, read_workspace, show_at, To};
use crate::{Db, Result};

/// A line that rests on an interface the target doesn't have (or a use a concurrent change's interface breaks).
#[derive(Debug, Clone)]
pub struct RestingViolation {
    pub txn_id: i64,
    /// The committed line, and the file it's in.
    pub file: String,
    pub line: String,
    /// The symbol it uses, the file defining it, and the two interfaces (None: absent).
    pub symbol: String,
    pub def_file: String,
    /// 'read' | 'notice' | 'peek' | 'rebase' | 'workspace' | 'concurrent use'
    pub rests_on: String,
    /// 'stale' | 'dirty' | 'interface-write'
    pub kind: String,
    pub rest_iface: Option<String>,
    pub target_iface: Option<String>,
    pub dirty: bool,
    pub written_at: Option<i64>,
    pub sender: Option<i64>,
    /// 'command' | 'warning'
    pub peek_source: Option<String>,
    /// High or medium (None: high).
    pub severity: Option<Severity>,
    pub judgement: Option<UseJudgement>,
}

#[derive(Debug, Clone, Default)]
pub struct RestingResult {
    pub lines_checked: i64,
    pub uses: i64,
    pub violations: Vec<RestingViolation>,
}

/// Options of `check_resting`.
#[derive(Debug, Clone, Default)]
pub struct RestingOpts {
    /// A maximal landing's per-checkpoint check: only the symbols the checked lines' own change made count as own.
    pub unit: bool,
    /// Dual rule: where the concurrent work starts (Some(None): unknown; None: the default).
    pub snapshot: Option<Option<String>>,
    /// Dual rule: where the concurrent work ends (default X).
    pub concurrent_tip: Option<String>,
}

thread_local! {
    static IFACES: RefCell<HashMap<(u64, usize, Lang, String), Option<String>>> = RefCell::new(HashMap::new());
}

fn content_key(c: &str) -> (u64, usize) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    c.hash(&mut h);
    (h.finish(), c.len())
}

/// The interface of `name` in a version of a file: its signatures (a Python class's with its fields), sorted.
pub fn iface_of(content: Option<&str>, lang: Lang, name: &str) -> Option<String> {
    let content = content?;
    let (h, n) = content_key(content);
    let key = (h, n, lang, name.to_string());
    if let Some(hit) = IFACES.with(|m| m.borrow().get(&key).cloned()) {
        return hit;
    }
    let mut sigs: Vec<String> = extract_symbols(content, lang)
        .into_iter()
        .filter(|s| s.qualname == name)
        .map(|s| {
            if lang == Lang::Python && s.kind == SymbolKind::Class {
                format!("{} {}", s.signature_text, class_key("x.py", Some(content), name).unwrap_or_default())
            } else {
                s.signature_text
            }
        })
        .collect();
    mascc_stig_git::git::sort_js(&mut sigs);
    let out = if sigs.is_empty() { None } else { Some(sigs.join(" | ")) };
    IFACES.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 100_000 {
            m.clear();
        }
        m.insert(key, out.clone());
    });
    out
}

#[derive(Debug, Clone)]
struct Observation {
    ts: i64,
    /// 'read' | 'notice' | 'peek' | 'rebase'
    kind: &'static str,
    content: Option<Rc<str>>,
    sender: Option<i64>,
    source: Option<String>,
    from: Option<Rc<str>>,
}

type Observations = IndexMap<String, Vec<Observation>>;

fn rc(s: Option<String>) -> Option<Rc<str>> {
    s.map(Rc::from)
}

/// A transaction's observations of each file, in time order: its reads, and the live notices delivered to it.
fn observations_of(db: &Db, repo_cwd: &str, txn: &TxnRow, x: &str) -> Result<Observations> {
    let mut obs: Observations = IndexMap::new();
    let reads: Vec<(String, Option<String>, i64, Option<String>)> = {
        let mut st = db.conn().prepare_cached(
            "SELECT r.path AS path, a.version_before AS v, COALESCE(c.rev_post, c.rev_pre) AS ts, c.head_commit AS head
       FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
       WHERE c.txn_id = ? AND c.status = 'ok' AND a.mode = 'read' AND r.kind = 'file' AND r.scope = 'repo'",
        )?;
        let rows = st.query_map(params![txn.id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get(3)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (path, v, ts, head) in reads {
        let content = v.and_then(|v| mascc_stig_git::batch::blob(repo_cwd, &v)).or_else(|| head.and_then(|h| show_at(repo_cwd, &h, &path)));
        obs.entry(path).or_default().push(Observation { ts, kind: "read", content: rc(content), sender: None, source: None, from: None });
    }
    let peeks: Vec<(String, Option<String>, Option<String>, i64, i64, String)> = {
        let mut st = db.conn().prepare_cached("SELECT path, content, own_content AS own, peer_txn AS peer, rev AS ts, source FROM peek WHERE txn_id = ?")?;
        let rows = st.query_map(params![txn.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, Option<i64>>(4)?.unwrap_or(0), r.get(5)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (path, content, own, peer, ts, source) in &peeks {
        if source == "warning" && content.is_some() {
            obs.entry(path.clone()).or_default().push(Observation {
                ts: *ts,
                kind: "peek",
                content: rc(content.clone()),
                sender: Some(*peer),
                source: Some(source.clone()),
                from: rc(own.clone()),
            });
        }
    }
    let notices: Vec<(i64, String, i64)> = {
        let mut st = db.conn().prepare_cached(
            "SELECT source_txn AS s, path, delivered_rev AS at FROM notification
       WHERE recipient_txn = ? AND delivered_at IS NOT NULL AND source_txn IS NOT NULL AND source_txn != ? AND path IS NOT NULL AND coalesce_key LIKE 'live:%'",
        )?;
        let rows = st.query_map(params![txn.id, txn.id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0))))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (s, path, at) in notices {
        let Some(u) = db.get_txn(s)? else { continue };
        let c = txn_change(db, repo_cwd, &u, x)?;
        let last_write: Option<i64> = db.conn().query_row(
            "SELECT MAX(COALESCE(c.rev_post, c.rev_pre)) AS ts FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
                WHERE c.txn_id = ? AND a.mode = 'write' AND r.path = ?",
            params![u.id, path],
            |r| r.get(0),
        )?;
        let Some(c) = c else { continue };
        match last_write {
            Some(lw) if lw <= at => {}
            _ => continue,
        }
        let content = match &c.to {
            To::Commit(cm) => show_at(repo_cwd, cm, &path),
            To::Workspace(w) => read_workspace(w, &path),
        };
        let from = show_at(repo_cwd, &c.from, &path);
        obs.entry(path).or_default().push(Observation { ts: at, kind: "notice", content: rc(content), sender: Some(u.id), source: None, from: rc(from) });
    }
    // A real read of the other version (not a look with `mascc diff`, which is no observation: looking is not depending).
    for (path, content, own, peer, ts, source) in peeks {
        if source == "read" {
            obs.entry(path).or_default().push(Observation { ts, kind: "peek", content: rc(content), sender: Some(peer), source: Some(source), from: rc(own) });
        }
    }
    for list in obs.values_mut() {
        list.sort_by_key(|o| o.ts);
    }
    Ok(obs)
}

#[derive(Debug, Clone)]
struct Refresh {
    to: String,
    from: String,
    ts: i64,
    before: Option<String>,
}

fn json_obj(d: &str) -> Option<serde_json::Value> {
    serde_json::from_str(d).ok()
}

/// The transaction's snapshot refreshes (lifecycle's 'refresh' events), oldest first.
fn refreshes_of(db: &Db, repo_cwd: &str, txn: &TxnRow) -> Result<Vec<Refresh>> {
    let events: Vec<(i64, Option<String>)> = {
        let mut st = db.conn().prepare_cached("SELECT rev AS ts, detail_json AS d FROM txn_event WHERE txn_id = ? AND kind = 'refresh' ORDER BY id")?;
        let rows = st.query_map(params![txn.id], |r| Ok((r.get::<_, Option<i64>>(0)?.unwrap_or(0), r.get(1)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    if events.is_empty() {
        return Ok(vec![]);
    }
    let heads: Vec<(String, i64)> = {
        let mut st = db.conn().prepare_cached("SELECT head_commit AS head, MIN(rev_pre) AS ts FROM call WHERE txn_id = ? AND head_commit IS NOT NULL GROUP BY head_commit ORDER BY ts")?;
        let rows = st.query_map(params![txn.id], |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut recorded: Vec<(String, i64)> = heads.clone();
    {
        let mut st = db.conn().prepare_cached("SELECT rev AS ts, detail_json AS d FROM txn_event WHERE txn_id = ? AND kind IN ('boundary', 'ready') AND detail_json IS NOT NULL")?;
        let rows: Vec<(i64, String)> = st.query_map(params![txn.id], |r| Ok((r.get::<_, Option<i64>>(0)?.unwrap_or(0), r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
        for (ts, d) in rows {
            let v = json_obj(&d);
            let head = v.as_ref().and_then(|v| v.get("head").and_then(|h| h.as_str()).or_else(|| v.get("tip").and_then(|h| h.as_str()))).unwrap_or("").to_string();
            if !head.is_empty() {
                recorded.push((head, ts));
            }
        }
    }
    recorded.sort_by(|a, b| b.1.cmp(&a.1));
    let reflog: Vec<String> = match &txn.branch {
        Some(b) => crate::workspaces::branch_reflog(std::path::Path::new(&repo_cwd.to_string()), &txn.workspace, b)
            .unwrap_or_default()
            .split('\n')
            .filter(|s| !s.is_empty())
            .map(|l| l.split('\t').next().unwrap_or("").to_string())
            .collect(),
        None => vec![],
    };
    let mut out = vec![];
    for (ets, d) in events {
        let v = d.as_deref().and_then(json_obj);
        let get = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(|x| x.as_str()).map(String::from);
        let (Some(to), Some(from)) = (get("to"), get("from")) else { continue };
        if !has_object(repo_cwd, &to) || !has_object(repo_cwd, &from) {
            continue;
        }
        let first = heads.iter().find(|(h, _)| has_object(repo_cwd, h) && is_ancestor(repo_cwd, &to, h));
        let ts = ets.min(first.map(|f| f.1).unwrap_or(ets));
        let lacks = |oid: &str| has_object(repo_cwd, oid) && !is_ancestor(repo_cwd, &to, oid);
        let before = reflog.iter().find(|o| lacks(o)).cloned().or_else(|| recorded.iter().find(|(h, t)| *t < ts && lacks(h)).map(|(h, _)| h.clone()));
        out.push(Refresh { to, from, ts, before });
    }
    Ok(out)
}

/// The latest observation of `file` made by `t` that conveyed `name`.
fn prior_observation<'a>(obs: &'a Observations, file: &str, t: i64, lang: Lang, name: &str, kinds: Option<&[&str]>) -> Option<&'a Observation> {
    obs.get(file)?
        .iter()
        .rfind(|o| {
            o.ts <= t
                && kinds.is_none_or(|k| k.contains(&o.kind))
                && (o.kind == "read" || iface_of(o.from.as_deref(), lang, name) != iface_of(o.content.as_deref(), lang, name))
        })
}

fn trimmed_lines(t: &str) -> HashSet<String> {
    t.split('\n').map(|x| mascc_stig_lang::js::trim(x).to_string()).collect()
}

/// Check the lines of a committed change (from → to) against the target X as it was when it landed. `landed_at`: the
/// revision it landed at (notices from senders that landed later are dirty). `landed_result`: the landing's result
/// (enables the dual rule).
#[allow(clippy::too_many_arguments)]
pub fn check_resting(
    db: &Db, repo_cwd: &str, txn: &TxnRow, lines_from: &str, lines_to: &str, x: &str, landed_at: Option<i64>, landed_result: Option<&str>, opts: &RestingOpts,
) -> Result<RestingResult> {
    let mut out = RestingResult::default();
    if !symbols_ready() {
        return Ok(out);
    }
    // Names on a source line that refer to a definition file, resolved once per (file text, definition file).
    type ByLine = (String, Vec<Option<Rc<str>>>, IndexMap<usize, IndexSet<String>>);
    let by_line: RefCell<HashMap<String, ByLine>> = RefCell::new(HashMap::new());
    let names_for = |file: &str, content: &str, line: usize, def_file: &str, versions: &[Option<Rc<str>>]| -> IndexSet<String> {
        if lang_for(file).is_none() || lang_for(def_file).is_none() {
            return IndexSet::new();
        }
        let k = format!("{file}\t{def_file}");
        let mut m = by_line.borrow_mut();
        let stale = match m.get(&k) {
            None => true,
            Some((c, v, _)) => c != content || v.len() != versions.len() || v.iter().zip(versions).any(|(a, b)| a.as_deref() != b.as_deref()),
        };
        if stale {
            let mut refs = NameRefs::new(None);
            refs.add(file, content, Lines::All, AddOpts::default());
            let texts: Vec<Option<&str>> = versions.iter().map(|v| v.as_deref()).collect();
            let names = refs.names_by_line(def_file, &texts);
            m.insert(k.clone(), (content.to_string(), versions.to_vec(), names));
        }
        m.get(&k).and_then(|(_, _, n)| n.get(&line).cloned()).unwrap_or_default()
    };
    let net = txn_change(db, repo_cwd, txn, x)?;
    let net_from = net.as_ref().map(|n| n.from.clone()).unwrap_or_else(|| lines_from.to_string());
    let net_to = match net.as_ref().map(|n| &n.to) {
        Some(To::Commit(c)) => c.clone(),
        _ => lines_to.to_string(),
    };
    let (own_from, own_to) = if opts.unit { (lines_from.to_string(), lines_to.to_string()) } else { (net_from.clone(), net_to.clone()) };
    let net_files = changed_files(repo_cwd, &own_from, &own_to);
    let modified = footprint_of(repo_cwd, &own_from, &To::Commit(own_to.clone()), &net_files).modified;
    let first_base = match &txn.base_commit {
        Some(b) => git_maybe(repo_cwd, &["merge-base", x, b]).unwrap_or_else(|| net_from.clone()),
        None => net_from.clone(),
    };
    let mut candidates: IndexSet<String> = changed_files(repo_cwd, &first_base, x).into_iter().filter(|f| lang_for(f).is_some()).collect();
    if opts.unit {
        for f in changed_files(repo_cwd, &net_from, lines_from) {
            if lang_for(&f).is_some() {
                candidates.insert(f);
            }
        }
    }

    let mut obs = observations_of(db, repo_cwd, txn, x)?;
    for (f, list) in &obs {
        if list.iter().any(|o| o.kind == "notice" || o.kind == "peek") {
            candidates.insert(f.clone());
        }
    }
    let refreshes = refreshes_of(db, repo_cwd, txn)?;
    for f in &candidates {
        for r in &refreshes {
            obs.entry(f.clone()).or_default().push(Observation {
                ts: r.ts,
                kind: "rebase",
                content: rc(show_at(repo_cwd, &r.to, f)),
                sender: None,
                source: None,
                from: rc(show_at(repo_cwd, &r.from, f)),
            });
        }
        if let Some(l) = obs.get_mut(f) {
            l.sort_by_key(|o| o.ts);
        }
    }

    let written = written_lines_of(db, txn.id)?;
    let last_write_of = |file: &str, text: &str| -> Option<WrittenLine> {
        let mut best: Option<&WrittenLine> = None;
        for w in written.get(file) {
            if w.line == text && best.is_none_or(|b| w.ts > b.ts) {
                best = Some(w);
            }
        }
        best.cloned()
    };
    let tip_lines: RefCell<HashMap<String, HashSet<String>>> = RefCell::new(HashMap::new());
    let unseen_write_time = |file: &str, text: &str| -> i64 {
        let mut t = txn.began_rev.unwrap_or(0);
        for r in &refreshes {
            let Some(before) = &r.before else { continue };
            let k = format!("{before}\t{file}");
            let mut tl = tip_lines.borrow_mut();
            let set = tl.entry(k).or_insert_with(|| show_at(repo_cwd, before, file).map(|c| trimmed_lines(&c)).unwrap_or_default());
            if !set.contains(text) {
                t = t.max(r.ts);
            }
        }
        t
    };
    let sender_landed = |u: i64| -> Result<Option<i64>> {
        let Some(t) = db.get_txn(u)? else { return Ok(None) };
        if t.status != "committed" {
            return Ok(None);
        }
        let ev: Option<Option<String>> = db
            .conn()
            .query_row("SELECT detail_json AS d FROM txn_event WHERE txn_id = ? AND kind = 'commit' ORDER BY id DESC LIMIT 1", params![u], |r| r.get(0))
            .optional()?;
        let d = ev.flatten().and_then(|d| json_obj(&d));
        let at = d.as_ref().and_then(|d| d.get("landed").and_then(|x| x.as_str()).or_else(|| d.get("tip").and_then(|x| x.as_str()))).map(String::from);
        if let Some(at) = at {
            if !is_ancestor(repo_cwd, &at, x) {
                return Ok(None);
            }
        }
        Ok(t.ended_rev)
    };

    let own_ifaces: RefCell<HashMap<String, Option<Option<String>>>> = RefCell::new(HashMap::new());
    let own_iface = |f: &str, lang: Lang, n: &str| -> Option<Option<String>> {
        own_ifaces
            .borrow_mut()
            .entry(format!("{f}\t{n}"))
            .or_insert_with(|| {
                let before = iface_of(show_at(repo_cwd, &net_from, f).as_deref(), lang, n);
                let mine = iface_of(show_at(repo_cwd, lines_from, f).as_deref(), lang, n);
                if before == mine {
                    None
                } else {
                    Some(mine)
                }
            })
            .clone()
    };
    let x_texts: RefCell<HashMap<String, Option<String>>> = RefCell::new(HashMap::new());
    let target_text = |f: &str| x_texts.borrow_mut().entry(f.to_string()).or_insert_with(|| show_at(repo_cwd, x, f)).clone();
    let x_iface = |f: &str, lang: Lang, n: &str| iface_of(target_text(f).as_deref(), lang, n);
    let versions_in: RefCell<HashMap<String, Vec<Option<Rc<str>>>>> = RefCell::new(HashMap::new());
    let versions_of = |f: &str, obs: &Observations| -> Vec<Option<Rc<str>>> {
        versions_in
            .borrow_mut()
            .entry(f.to_string())
            .or_insert_with(|| {
                let mut v = vec![rc(target_text(f)), rc(show_at(repo_cwd, &first_base, f))];
                v.extend(obs.get(f).into_iter().flatten().map(|o| o.content.clone()));
                v
            })
            .clone()
    };
    let names_in: RefCell<HashMap<String, HashSet<String>>> = RefCell::new(HashMap::new());
    let defined_in = |f: &str, lang: Lang, obs: &Observations| -> HashSet<String> {
        if let Some(s) = names_in.borrow().get(f) {
            return s.clone();
        }
        let mut set = HashSet::new();
        for v in versions_of(f, obs).into_iter().flatten() {
            for s in extract_symbols(&v, lang) {
                set.insert(s.qualname);
            }
        }
        names_in.borrow_mut().insert(f.to_string(), set.clone());
        set
    };
    let defined: HashMap<String, (Lang, HashSet<String>, Vec<Option<Rc<str>>>)> =
        candidates.iter().filter_map(|f| lang_for(f).map(|l| (f.clone(), (l, defined_in(f, l, &obs), versions_of(f, &obs))))).collect();

    for file in changed_files(repo_cwd, lines_from, lines_to) {
        let Some(content) = show_at(repo_cwd, lines_to, &file) else { continue };
        let text: Vec<&str> = content.split('\n').collect();
        let survived = landed_result.and_then(|lr| show_at(repo_cwd, lr, &file)).map(|t| trimmed_lines(&t));
        for h in diff_hunks(repo_cwd, lines_from, lines_to, &file) {
            for l in h.new.0..=h.new.1 {
                let line = mascc_stig_lang::js::trim(text.get((l - 1) as usize).copied().unwrap_or("")).to_string();
                if line.is_empty() || survived.as_ref().is_some_and(|s| !s.contains(&line)) {
                    continue;
                }
                out.lines_checked += 1;
                let w = last_write_of(&file, &line);
                let t = w.as_ref().map(|w| w.ts).unwrap_or_else(|| unseen_write_time(&file, &line));
                for def_file in &candidates {
                    // A noticed file without a parser defines nothing mascc can resolve (namesFor: none).
                    let Some((lang, defined, versions)) = defined.get(def_file) else { continue };
                    let lang = *lang;
                    let names = names_for(&file, &content, l as usize, def_file, versions);
                    for n in &names {
                        if !defined.contains(n) || modified.contains(&format!("{def_file}:{n}")) {
                            continue;
                        }
                        out.uses += 1;
                        let prior = prior_observation(&obs, def_file, t, lang, n, None);
                        let fallback_rev = w.as_ref().and_then(|w| w.head.clone()).or_else(|| txn.base_commit.clone()).unwrap_or_else(|| first_base.clone());
                        let rest_content: Option<Rc<str>> = match prior {
                            Some(p) => p.content.clone(),
                            None => rc(show_at(repo_cwd, &fallback_rev, def_file)),
                        };
                        if prior.is_some_and(|p| p.content.is_none()) {
                            continue;
                        }
                        let mut rest_iface = iface_of(rest_content.as_deref(), lang, n);
                        let mut own_version = false;
                        if opts.unit {
                            if let Some(own) = own_iface(def_file, lang, n) {
                                rest_iface = own;
                                own_version = true;
                            }
                        }
                        let target_iface = x_iface(def_file, lang, n);
                        let use_at = || ResolvedUse::new(&file, &content, l as usize);
                        if rest_iface == target_iface {
                            let from_peer = prior.is_some_and(|p| p.kind == "notice" || p.kind == "peek");
                            if !from_peer || own_version || n.contains('.') {
                                continue;
                            }
                            let local = prior_observation(&obs, def_file, t, lang, n, Some(&["read", "rebase"]));
                            let local_content: Option<Rc<str>> = match local {
                                Some(p) => p.content.clone(),
                                None => rc(show_at(repo_cwd, &fallback_rev, def_file)),
                            };
                            let local_iface = iface_of(local_content.as_deref(), lang, n);
                            if local_content.is_none() || local_iface == target_iface {
                                continue;
                            }
                            let j = judge_use(def_file, local_content.as_deref(), target_text(def_file).as_deref(), n, &use_at());
                            if j.verdict != Verdict::Breaks {
                                continue;
                            }
                            out.violations.push(RestingViolation {
                                txn_id: txn.id,
                                file: file.clone(),
                                line: line.clone(),
                                symbol: n.clone(),
                                def_file: def_file.clone(),
                                rests_on: local.map(|p| p.kind).unwrap_or("workspace").into(),
                                kind: "stale".into(),
                                rest_iface: local_iface,
                                target_iface,
                                dirty: false,
                                written_at: w.as_ref().map(|w| w.ts),
                                sender: None,
                                peek_source: None,
                                severity: Some(Severity::High),
                                judgement: Some(j),
                            });
                            continue;
                        }
                        let j = if own_version || n.contains('.') { None } else { Some(judge_use(def_file, rest_content.as_deref(), target_text(def_file).as_deref(), n, &use_at())) };
                        if j.as_ref().is_some_and(|j| j.verdict == Verdict::Compatible) {
                            continue;
                        }
                        let from_peer = prior.is_some_and(|p| p.kind == "notice" || p.kind == "peek");
                        let landed = match prior.and_then(|p| p.sender) {
                            Some(s) if from_peer => sender_landed(s)?,
                            _ => None,
                        };
                        let dirty = from_peer && (landed.is_none() || landed_at.is_some_and(|la| landed.unwrap() > la));
                        let severity = match &j {
                            Some(j) => severity_of(j).map(|s| s.severity()).unwrap_or(Severity::High),
                            None => Severity::High,
                        };
                        out.violations.push(RestingViolation {
                            txn_id: txn.id,
                            file: file.clone(),
                            line: line.clone(),
                            symbol: n.clone(),
                            def_file: def_file.clone(),
                            rests_on: prior.map(|p| p.kind).unwrap_or("workspace").into(),
                            kind: if dirty { "dirty" } else { "stale" }.into(),
                            rest_iface,
                            target_iface,
                            dirty,
                            written_at: w.as_ref().map(|w| w.ts),
                            sender: prior.and_then(|p| p.sender),
                            peek_source: prior.and_then(|p| p.source.clone()),
                            severity: Some(severity),
                            judgement: j,
                        });
                    }
                }
            }
        }
    }
    // The dual (interface-write rule).
    if let Some(landed_result) = landed_result {
        let parents: Vec<String> =
            git_maybe(repo_cwd, &["rev-list", "--parents", "-n", "1", landed_result]).unwrap_or_default().split(' ').skip(1).map(String::from).collect();
        let snapshot = match &opts.snapshot {
            Some(s) => s.clone(),
            None if parents.len() == 2 => git_maybe(repo_cwd, &["merge-base", &parents[0], &parents[1]]),
            None => Some(first_base.clone()),
        };
        let ct = opts.concurrent_tip.clone().unwrap_or_else(|| x.to_string());
        if let Some(snapshot) = snapshot.filter(|s| *s != ct) {
            let writers: RefCell<HashMap<i64, Rc<(Observations, WrittenLines)>>> = RefCell::new(HashMap::new());
            let writer_rest_iface = |f: &str, line: &str, def_file: &str, lang: Lang, name: &str| -> Result<Option<Option<String>>> {
                let others: Vec<TxnRow> = {
                    let mut st = db.conn().prepare_cached("SELECT * FROM txn_workspace WHERE id != ? AND status = 'committed'")?;
                    let rows = st.query_map(params![txn.id], TxnRow::from_row)?;
                    rows.collect::<std::result::Result<_, _>>()?
                };
                for u in others {
                    let wu = writers.borrow().get(&u.id).cloned();
                    let wu = match wu {
                        Some(w) => w,
                        None => {
                            let w = Rc::new((observations_of(db, repo_cwd, &u, x)?, written_lines_of(db, u.id)?));
                            writers.borrow_mut().insert(u.id, w.clone());
                            w
                        }
                    };
                    let mut cands: Vec<&WrittenLine> = wu.1.get(f).iter().filter(|x| x.line == line).collect();
                    cands.sort_by(|a, b| b.ts.cmp(&a.ts));
                    let Some(w) = cands.first() else { continue };
                    let prior = prior_observation(&wu.0, def_file, w.ts, lang, name, None);
                    let content: Option<String> = match prior {
                        Some(p) => p.content.as_deref().map(String::from),
                        None => {
                            let rev = w.head.clone().or_else(|| u.base_commit.clone()).unwrap_or_else(|| snapshot.clone());
                            show_at(repo_cwd, &rev, def_file)
                        }
                    };
                    return Ok(Some(iface_of(content.as_deref(), lang, name)));
                }
                Ok(None)
            };
            let concurrent_files: Vec<String> = changed_files(repo_cwd, &snapshot, &ct).into_iter().filter(|f| lang_for(f).is_some()).collect();
            for file in changed_files(repo_cwd, lines_from, lines_to) {
                let Some(lang) = lang_for(&file) else { continue };
                let before = show_at(repo_cwd, lines_from, &file).unwrap_or_default();
                let Some(after) = show_at(repo_cwd, lines_to, &file) else { continue };
                let mut callees: Option<Vec<CalleeChange>> = None;
                for c in signature_changes(&before, &after, lang) {
                    let name = c.qualname.clone();
                    let cs = callees.get_or_insert_with(|| callee_changes(&file, &symbol_diff(&before, &after, lang).unwrap_or_default()));
                    let callee = cs.iter().find(|x| x.name == name && !x.removed && x.params.is_some() && !x.returns).cloned();
                    let landed_iface = iface_of(show_at(repo_cwd, landed_result, &file).as_deref(), lang, &name);
                    if iface_of(show_at(repo_cwd, x, &file).as_deref(), lang, &name) == landed_iface {
                        continue;
                    }
                    let versions: Vec<Option<Rc<str>>> = vec![Some(Rc::from(before.as_str())), Some(Rc::from(after.as_str()))];
                    for f in &concurrent_files {
                        let Some(result) = show_at(repo_cwd, landed_result, f) else { continue };
                        let kept = trimmed_lines(&result);
                        let their_content = show_at(repo_cwd, &ct, f).unwrap_or_default();
                        let theirs: Vec<&str> = their_content.split('\n').collect();
                        for h in diff_hunks(repo_cwd, &snapshot, &ct, f) {
                            for l in h.new.0..=h.new.1 {
                                let line = mascc_stig_lang::js::trim(theirs.get((l - 1) as usize).copied().unwrap_or("")).to_string();
                                if line.is_empty() || !kept.contains(&line) || !names_for(f, &their_content, l as usize, &file, &versions).contains(&name) {
                                    continue;
                                }
                                let j = judge_use(&file, Some(&before), Some(&after), &name, &ResolvedUse::new(f, &their_content, l as usize));
                                if j.verdict == Verdict::Compatible {
                                    continue;
                                }
                                if let Some(callee) = &callee {
                                    let lines: HashSet<usize> = [l as usize].into_iter().collect();
                                    let sites = call_sites(f, &their_content, callee, &[Some(&before), Some(&after)], Some(&lines));
                                    if !sites.is_empty() && sites.iter().all(|s| s.form == Form::Ok) {
                                        continue;
                                    }
                                }
                                if landed_iface.is_some() && writer_rest_iface(f, &line, &file, lang, &name)? == Some(landed_iface.clone()) {
                                    continue;
                                }
                                let severity = severity_of(&j).map(|s| s.severity()).unwrap_or(Severity::High);
                                out.violations.push(RestingViolation {
                                    txn_id: txn.id,
                                    file: f.clone(),
                                    line,
                                    symbol: name.clone(),
                                    def_file: file.clone(),
                                    rests_on: "concurrent use".into(),
                                    kind: "interface-write".into(),
                                    rest_iface: Some(c.before.clone()),
                                    target_iface: c.after.clone(),
                                    dirty: false,
                                    written_at: None,
                                    sender: None,
                                    peek_source: None,
                                    severity: Some(severity),
                                    judgement: Some(j),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}
