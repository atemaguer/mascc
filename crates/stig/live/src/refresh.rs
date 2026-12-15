//! automation.sync auto: mascc brings the integration branch into an agent's workspace itself, at a
//! tool-call boundary, when a change that landed there concerns the agent's work and the merge is clean. The agent's
//! warning then says "the change is in your workspace now; these calls of yours still use the old version".
//!
//! Safety, in order: the policy (mode auto, not the main checkout, not a workspace on the target, not a shared checkout);
//! no merge, rebase, cherry-pick, revert or bisect in progress, no git lock, no other tool call in flight in the
//! workspace; then a merge that touches nothing until it is known to be clean:
//!   1. `git merge-tree` of HEAD and the target (the committed side; skipped for a fast-forward);
//!   2. the workspace as a tree (a copy of the index that keeps the index's time, `git add -A` into it, `write-tree`),
//!      merged three-way with step 1's result over HEAD's tree (the uncommitted side);
//!   3. only then: `read-tree -m -u` from the workspace's tree to the result, `update-ref HEAD` with the old value
//!      (compare and swap), and the index moved two-way from HEAD's tree to the new one.
//!
//! A failure at step 3 restores the workspace, the index and HEAD exactly, and falls back to advice.

pub use mascc_stig_core::workspace::SkipReason;
use mascc_stig_core::workspace::{SyncOutcome, Workspace};
use mascc_stig_git::git_worktree::inflight;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use mascc_stig_check::compat::{judge_use, ResolvedUse, Verdict as UseVerdict};
use mascc_stig_check::refresh::{pending_sentence, refresh_blocked, RefreshMode};
use mascc_stig_check::RepoContext;
use mascc_stig_core::agent::agent_word;
use mascc_stig_core::{NewNotification, TxnRow};
use mascc_stig_git::git::{run as git_run, RunError, RunOpts};
use mascc_stig_git::gitinfo::{find_repo, read_head, read_ref};
use mascc_stig_lang::callers::{call_sites, callee_changes, change_words, CallSite, Form};
use mascc_stig_lang::js::{trim, utf16_len};
use mascc_stig_lang::livesymbols::{judge, symbol_diff, ChangeFacet, ChangeKind, Footprint, Status, SymbolChange};
use mascc_stig_lang::parse::lang_for;
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs, Resolution};
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{SqliteStore, Store, StoreError, StoreResult};
use serde_json::{json, Map, Value};

use crate::live::code_line;
use crate::util::{other, read_utf8, rows, stringify};

/// A changed symbol the work must adapt to, and its own code that still uses the old version.
#[derive(Debug, Clone, PartialEq)]
pub struct AdaptItem {
    pub symbol: String,
    pub path: String,
    pub change: String,
    /// The new signature, and the new return statement when it changed.
    pub now: Option<(String, Option<String>)>,
    /// The work's own lines that use the symbol, `path:line`; `old`: they still use the old version (None: can't tell).
    pub sites: Vec<(String, Option<bool>)>,
    /// The other direction (the second lander): calls the target added of code the work changed.
    pub callers: Option<Vec<(String, usize, String)>>,
}

impl AdaptItem {
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("symbol".into(), json!(self.symbol));
        o.insert("path".into(), json!(self.path));
        o.insert("change".into(), json!(self.change));
        o.insert("now".into(), match &self.now {
            Some((sig, ret)) => json!({ "sig": sig, "returns": ret }),
            None => Value::Null,
        });
        o.insert("sites".into(), Value::Array(self.sites.iter().map(|(at, old)| json!({ "at": at, "old": old })).collect()));
        if let Some(cs) = &self.callers {
            o.insert("callers".into(), Value::Array(cs.iter().map(|(p, l, t)| json!({ "path": p, "line": l, "text": t })).collect()));
        }
        Value::Object(o)
    }
}

/// A work that landed on the target, with who and the changed files it wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct LandedWork {
    pub txn_id: i64,
    pub agent: String,
    pub files: Vec<String>,
}

/// What a sync did.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncResult {
    Merged { target: String, from: String, head: String, tip: String, fast_forward: bool, files: Vec<String>, landed: Vec<LandedWork>, adapt: Vec<AdaptItem>, text: String, ms: i64 },
    Skipped { reason: SkipReason, target: Option<String>, files: Vec<String>, detail: String, text: Option<String>, ms: i64 },
}

impl SyncResult {
    /// The SDK's object (src/sdk.ts SyncResult).
    pub fn to_json(&self) -> Value {
        match self {
            SyncResult::Merged { target, from, head, tip, fast_forward, files, landed, adapt, text, ms } => json!({
                "result": "merged", "target": target, "from": from, "head": head, "tip": tip, "fastForward": fast_forward, "files": files,
                "landed": landed.iter().map(|l| json!({ "txnId": l.txn_id, "agent": l.agent, "files": l.files })).collect::<Vec<_>>(),
                "adapt": adapt.iter().map(AdaptItem::to_json).collect::<Vec<_>>(), "text": text, "ms": ms,
            }),
            SyncResult::Skipped { reason, target, files, detail, text, ms } => json!({
                "result": "skipped", "reason": reason.as_str(), "target": target, "files": files, "detail": detail, "text": text, "ms": ms,
            }),
        }
    }
}

/// Time a sync may take in the hook (the hook's own timeout is 10 s; Codex drops a hook that runs past it, silently).
pub const REFRESH_BUDGET_MS: f64 = 3000.0;
/// A hook that has already run this long doesn't start a sync.
pub const HOOK_SPENT_MS: f64 = 4000.0;
const MAX_SITES: usize = 3;
const MAX_ITEMS: usize = 3;
const MAX_TEXT: usize = 1400;

pub use mascc_stig_check::refresh::refresh_mode;

// ---------------------------------------------------------------- git

/// The wall clock (Date.now()), which deadlines are in.
fn wall() -> i64 {
    mascc_stig_core::clock::wall_ms()
}

struct Run {
    code: i32,
    out: String,
    err: String,
}

enum Fail {
    Budget,
    Step(String),
}

fn run_env(cwd: &str, args: &[&str], env: &[(&str, &OsStr)], timeout_ms: Option<i64>) -> Result<Run, Fail> {
    let o = RunOpts { env: env.to_vec(), timeout: timeout_ms.map(|t| Duration::from_millis(t.max(1) as u64)), input: None };
    match git_run(cwd, args, &o) {
        Ok(r) => Ok(Run { code: r.code, out: r.out, err: r.err }),
        Err(RunError::Timeout) => Err(Fail::Budget),
        Err(RunError::Spawn(e)) => Ok(Run { code: -1, out: String::new(), err: e }),
    }
}

fn run(cwd: &str, args: &[&str]) -> Run {
    run_env(cwd, args, &[], None).unwrap_or(Run { code: -1, out: String::new(), err: "time budget".into() })
}

fn must(r: Run, what: &str) -> Result<String, Fail> {
    if r.code != 0 {
        return Err(Fail::Step(format!("{what}: {}", if r.err.is_empty() { format!("exit {}", r.code) } else { r.err })));
    }
    Ok(r.out)
}

// ---------------------------------------------------------------- whether to sync

/// A landing on the target to consider for a work.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshTarget {
    pub txn: TxnRow,
    pub target: String,
    pub tip: String,
    pub head: Option<String>,
}

fn last_check(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<Value>> {
    let d: Option<Option<String>> = db.one("SELECT detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('refresh', 'refresh_skip') ORDER BY id DESC LIMIT 1", [txn_id])?;
    Ok(d.flatten().and_then(|d| serde_json::from_str::<Value>(&d).ok()).filter(Value::is_object))
}

fn max_access(db: &SqliteStore, txn_id: i64) -> StoreResult<i64> {
    Ok(db.one::<Option<i64>>("SELECT MAX(a.id) FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ?", [txn_id])?.flatten().unwrap_or(0))
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

/// Cheap (no git process): is there something to consider for this work? The target's tip differs from HEAD, and this
/// (tip, HEAD) pair wasn't already judged; a pair judged not relevant is judged again when the work has since read or
/// written one of the files that changed.
pub fn refresh_due(db: &SqliteStore, ctx: &RepoContext, txn: &TxnRow, target: Option<&str>, workspace_root: &str) -> StoreResult<Option<RefreshTarget>> {
    if target.is_none() {
        return Ok(None);
    }
    let repo = if Path::new(workspace_root) == ctx.repo.workspace_root { Some(ctx.repo.clone()) } else { find_repo(workspace_root) };
    let Some(repo) = repo else { return Ok(None) };
    refresh_due_at(db, ctx, txn, target, read_head(&repo).commit)
}

/// [`refresh_due`] for a workspace whose HEAD is `head` (a workspace on another machine: as its event says).
pub fn refresh_due_at(db: &SqliteStore, ctx: &RepoContext, txn: &TxnRow, target: Option<&str>, head: Option<String>) -> StoreResult<Option<RefreshTarget>> {
    let Some(target) = target else { return Ok(None) };
    // The target's tip as the coordinator has it (a clone's own branch of that name is only as new as its last fetch).
    let Some(tip) = read_ref(&ctx.repo, &format!("refs/heads/{target}")) else { return Ok(None) };
    let tip = visible_tip(db, target, tip)?;
    if head.as_deref() == Some(tip.as_str()) {
        return Ok(None);
    }
    if let Some(last) = last_check(db, txn.id)? {
        let head_v = head.clone().map(Value::String).unwrap_or(Value::Null);
        let same = last.get("tip").and_then(Value::as_str) == Some(tip.as_str()) && last.get("head") == Some(&head_v) && last.get("retry").is_none_or(|r| r.as_bool() != Some(true));
        // Advice that announces this sync is waiting for it: it is tried, whatever an earlier check found.
        if same && held_promises(db, txn.id)?.is_empty() {
            let changed = str_list(last.get("changed"));
            if last.get("reason").and_then(Value::as_str) != Some("not_relevant") || changed.is_empty() {
                return Ok(None);
            }
            let since = last.get("access").and_then(Value::as_i64).unwrap_or(0);
            let ph = vec!["?"; changed.len()].join(", ");
            let sql = format!(
                "SELECT 1 FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id WHERE c.txn_id = ? AND a.id > ? AND r.path IN ({ph}) LIMIT 1"
            );
            let mut p: Vec<mascc_stig_store::rusqlite::types::Value> = vec![txn.id.into(), since.into()];
            p.extend(changed.into_iter().map(Into::into));
            let touched: Option<i64> = db.conn().prepare(&sql)?.query_row(mascc_stig_store::rusqlite::params_from_iter(p), |r| r.get(0)).optional()?;
            if touched.is_none() {
                return Ok(None);
            }
        }
    }
    Ok(Some(RefreshTarget { txn: txn.clone(), target: target.to_string(), tip, head }))
}

/// Test only (`MASCC_TEST_NEWS_DELAY_MS`, spec/hooks.md §7): the target's tip as the automatic sync may know it. A
/// landing is news until it is the delay old: walking back from the tip, each landing mascc recorded (`commit_rec`,
/// landed or partial, onto this target) that finished less than the delay ago is undone to the tip it was validated
/// against. The walk stops at the first older landing, or at a tip no recorded landing made (the target moved outside
/// mascc: seen at once). Without the setting: the tip.
pub fn visible_tip(db: &SqliteStore, target: &str, tip: String) -> StoreResult<String> {
    let delay = mascc_stig_core::clock::news_delay_ms();
    if delay <= 0 {
        return Ok(tip);
    }
    let since = mascc_stig_core::clock::now_ms().saturating_sub(delay);
    let young: Vec<(Option<String>, Option<String>)> = crate::util::rows(
        db,
        "SELECT candidate, target_tip FROM commit_rec WHERE target = ? AND result IN ('landed', 'partial') AND finished_at > ? ORDER BY id DESC",
        params![target, since],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut tip = tip;
    for (candidate, before) in young {
        match (candidate, before) {
            (Some(c), Some(b)) if c == tip => tip = b,
            _ => {}
        }
    }
    Ok(tip)
}

/// Tools that end within seconds: a call of one still pending after SHORT_CALL_MS lost its Post event.
const SHORT_TOOLS: &[&str] = &["Read", "Edit", "MultiEdit", "Write", "NotebookEdit", "Grep", "Glob", "LS", "TodoWrite", "WebFetch", "WebSearch"];
pub const SHORT_CALL_MS: i64 = 30_000;
const LONG_CALL_MS: i64 = 10 * 60_000;

/// How long a call of `tool` still pending holds a sync back: after that, it lost its Post event.
pub fn lost_after_ms(tool: Option<&str>) -> i64 {
    if tool.is_some_and(|t| SHORT_TOOLS.contains(&t)) { SHORT_CALL_MS } else { LONG_CALL_MS }
}

/// The detail of a sync's skip while another tool call runs in its workspace (the clone's hook says the same).
pub const IN_FLIGHT: &str = "another tool call is running in this workspace";

/// Another tool call of this workspace (on this machine) is still running: don't change files under it. (tool, session).
pub fn call_in_flight(db: &SqliteStore, workspace_id: &str, except_call: Option<i64>, now: i64) -> StoreResult<Option<(Option<String>, Option<String>)>> {
    let ph = vec!["?"; SHORT_TOOLS.len()].join(", ");
    let sql = format!(
        "SELECT tool_name, session_id FROM call WHERE workspace_id = ? AND status = 'pending' AND id != ?
           AND ts_pre > (CASE WHEN tool_name IN ({ph}) THEN ? ELSE ? END) ORDER BY id DESC LIMIT 1"
    );
    let mut p: Vec<mascc_stig_store::rusqlite::types::Value> = vec![workspace_id.to_string().into(), except_call.unwrap_or(-1).into()];
    p.extend(SHORT_TOOLS.iter().map(|t| t.to_string().into()));
    p.push((now - SHORT_CALL_MS).into());
    p.push((now - LONG_CALL_MS).into());
    Ok(db.conn().prepare_cached(&sql)?.query_row(mascc_stig_store::rusqlite::params_from_iter(p), |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

// ---------------------------------------------------------------- relevance and what to adapt

/// The work's footprint: files it read and wrote, and its own lines (trimmed text) per file it wrote.
struct Fp {
    read: IndexSet<String>,
    wrote: IndexSet<String>,
    mine: IndexMap<String, HashSet<String>>,
    refs: NameRefs,
}

/// The workspace's files as they are now (uncommitted changes included), by workspace-relative path: its directory,
/// or, for a workspace on another machine, its published state.
#[derive(Clone)]
struct Files(std::rc::Rc<ReadFile>);

type ReadFile = dyn Fn(&str) -> Option<String>;

impl Files {
    fn of(ws: &Workspace, elsewhere: bool) -> Files {
        if elsewhere {
            let content = mascc_stig_git::kinds::of(ws).and_then(|k| k.content(ws));
            return Files(std::rc::Rc::new(move |p: &str| content.as_ref().and_then(|c| c.read_text(p).ok().flatten())));
        }
        let root = ws.locator.clone();
        Files(std::rc::Rc::new(move |p: &str| read_utf8(&Path::new(&root).join(p))))
    }
    fn read(&self, p: &str) -> Option<String> {
        (self.0)(p)
    }
}

fn reader_of(files: &Files) -> mascc_stig_lang::references::Reader {
    let f = files.clone();
    Box::new(move |p: &str| f.read(p))
}

/// The uses on the work's own lines (`mine`) in its copy of each file.
fn refs_of(files: &Files, mine: &IndexMap<String, HashSet<String>>) -> NameRefs {
    let mut refs = NameRefs::new(Some(reader_of(files)));
    for (p, lines) in mine {
        let Some(text) = files.read(p) else { continue };
        let mut at = HashSet::new();
        for (i, l) in text.split('\n').enumerate() {
            let t = trim(l);
            if !t.is_empty() && lines.contains(t) {
                at.insert(i + 1);
            }
        }
        if !at.is_empty() {
            refs.add(p, &text, Lines::Set(&at), AddOpts::default());
        }
    }
    refs
}

fn footprint(db: &SqliteStore, txn_id: i64, cwd: &str, files: &Files, base: &str) -> StoreResult<Fp> {
    let list = rows(
        db,
        "SELECT DISTINCT r.path, a.mode FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND r.kind = 'file' AND r.scope = 'repo' AND a.mode IN ('read', 'write')",
        [txn_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )?;
    let read: IndexSet<String> = list.iter().filter(|r| r.1 == "read").map(|r| r.0.clone()).collect();
    let wrote: IndexSet<String> = list.iter().filter(|r| r.1 == "write").map(|r| r.0.clone()).collect();
    let written = mascc_stig_check::si::written_lines_of(db, txn_id).map_err(other)?;
    let mut mine: IndexMap<String, HashSet<String>> = IndexMap::new();
    for (p, lines) in &written.lines {
        mine.insert(p.clone(), lines.iter().map(|l| l.line.clone()).collect());
    }
    for p in &wrote {
        if mine.get(p).is_some_and(|s| !s.is_empty()) && !written.opaque.contains_key(p) {
            continue;
        }
        let Some(now) = files.read(p) else { continue };
        let was = run(cwd, &["show", &format!("{base}:{p}")]);
        let old_text = if was.code == 0 { was.out } else { String::new() };
        let old: HashSet<&str> = old_text.split('\n').map(trim).collect();
        let set = mine.entry(p.clone()).or_default();
        for l in now.split('\n') {
            let t = trim(l);
            if !t.is_empty() && !old.contains(t) {
                set.insert(t.to_string());
            }
        }
    }
    let refs = refs_of(files, &mine);
    Ok(Fp { read, wrote, mine, refs })
}

struct ChangeAt {
    path: String,
    change: SymbolChange,
    texts: (String, String),
}

struct Relevance {
    relevant: bool,
    changed: Vec<String>,
    hits: Vec<String>,
    changes: Vec<ChangeAt>,
}

/// Does what changed on the target since `base` concern the work? The warnings' rule, by file when no parser applies.
fn relevance_of(fp: &Fp, cwd: &str, base: &str, tip: &str, deadline: i64) -> Result<Relevance, Fail> {
    let left = || (deadline - wall()).max(1);
    let changed: Vec<String> = must(run_env(cwd, &["diff", "--no-renames", "--name-only", base, tip], &[], Some(left()))?, "diff")?.split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let hits: Vec<String> = changed.iter().filter(|f| fp.read.contains(*f) || fp.wrote.contains(*f)).cloned().collect();
    let mut out = Relevance { relevant: false, changed: changed.clone(), hits: hits.clone(), changes: vec![] };
    for f in &hits {
        let lang = lang_for(f);
        let before = run_env(cwd, &["show", &format!("{base}:{f}")], &[], Some(left()))?;
        let after = run_env(cwd, &["show", &format!("{tip}:{f}")], &[], Some(left()))?;
        let changes = match lang.filter(|_| crate::symbols::ready()) {
            Some(l) if before.code == 0 && after.code == 0 => symbol_diff(&before.out, &after.out, l),
            _ => None,
        };
        if let Some(cs) = &changes {
            for c in cs {
                out.changes.push(ChangeAt { path: f.clone(), change: c.clone(), texts: (before.out.clone(), after.out.clone()) });
            }
        }
        let Some(cs) = changes.filter(|_| !fp.wrote.contains(f)) else {
            out.relevant = true; // it changed the file too, or no parser judges it: by file
            continue;
        };
        let reads = if fp.read.contains(f) { None } else { Some(HashSet::new()) };
        let v = judge(&cs, &Footprint { file: f, def_texts: vec![Some(&before.out), Some(&after.out)], reads, refs: &fp.refs, changes: None });
        if v.relevant {
            out.relevant = true;
        }
    }
    Ok(out)
}

/// Works that landed on the target between `base` and `tip`, with who and the changed files they wrote.
fn landed_works(db: &SqliteStore, cwd: &str, txn_id: i64, base: &str, tip: &str, changed: &[String], since: i64) -> StoreResult<Vec<LandedWork>> {
    let list = rows(
        db,
        "SELECT t.id, e.detail_json FROM txn t JOIN txn_event e ON e.txn_id = t.id AND e.kind = 'commit'
          WHERE t.status = 'committed' AND t.id != ? AND COALESCE(t.ended_rev, e.rev) >= ? ORDER BY e.id DESC LIMIT 20",
        params![txn_id, since],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
    )?;
    let set: HashSet<&str> = changed.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for (id, d) in list {
        let d: Value = d.as_deref().and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null);
        let c = d.get("landed").and_then(Value::as_str).or_else(|| d.get("tip").and_then(Value::as_str));
        let Some(c) = c.filter(|c| !c.is_empty()) else { continue };
        if run(cwd, &["merge-base", "--is-ancestor", c, tip]).code != 0 || run(cwd, &["merge-base", "--is-ancestor", c, base]).code == 0 {
            continue;
        }
        let files: Vec<String> = rows(
            db,
            "SELECT DISTINCT r.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
              WHERE c.txn_id = ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo'",
            [id],
            |r| r.get::<_, String>(0),
        )?
        .into_iter()
        .filter(|p| set.contains(p.as_str()))
        .collect();
        let s: Option<(String, Option<String>)> = db
            .conn()
            .prepare_cached(
                "SELECT c.session_id, COALESCE(s.label, ps.label) FROM call c LEFT JOIN session s ON s.id = c.session_id
                  LEFT JOIN session ps ON ps.id = s.parent_id WHERE c.txn_id = ? AND c.session_id IS NOT NULL ORDER BY c.id LIMIT 1",
            )?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let agent = match s {
            Some((sid, label)) => agent_word(label.as_deref(), &sid),
            None => "another work".to_string(),
        };
        out.push(LandedWork { txn_id: id, agent, files });
    }
    Ok(out)
}

struct Arity {
    required: usize,
    total: usize,
    varargs: bool,
}

/// Parameter names of a signature line: required, total, varargs.
fn arity(sig: &str) -> Option<Arity> {
    let open = sig.find('(')?;
    let inner = args_at(sig, open)?;
    let params: Vec<&String> = inner.iter().filter(|p| !p.is_empty() && *p != "self" && *p != "cls" && *p != "*" && *p != "/").collect();
    let star = |p: &str| p.starts_with('*') || p.starts_with("...");
    let varargs = params.iter().any(|p| star(p));
    let plain: Vec<&&String> = params.iter().filter(|p| !star(p)).collect();
    Some(Arity { required: plain.iter().filter(|p| !p.contains('=') && !p.contains('?')).count(), total: plain.len(), varargs })
}

/// The comma-separated arguments inside the parentheses that open at byte `open`, trimmed; None if they don't close.
fn args_at(s: &str, open: usize) -> Option<Vec<String>> {
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    for ch in s[open..].chars() {
        let p = prev;
        prev = Some(ch);
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q && p != Some('\\') {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            quote = Some(ch);
            cur.push(ch);
            continue;
        }
        if "([{".contains(ch) {
            depth += 1;
            if depth == 1 {
                continue;
            }
        } else if ")]}".contains(ch) {
            depth -= 1;
            if depth == 0 {
                if !trim(&cur).is_empty() || !out.is_empty() {
                    out.push(trim(&cur).to_string());
                }
                return Some(out);
            }
        } else if ch == ',' && depth == 1 {
            out.push(trim(&cur).to_string());
            cur.clear();
            continue;
        }
        cur.push(ch);
    }
    None
}

/// A change a reader must know before using the symbol: its signature, its removal, or the shape of what it returns.
fn interface_change(c: &SymbolChange) -> bool {
    c.status == Status::Removed || c.facets.contains(&ChangeFacet::Signature) || c.advice.as_deref().is_some_and(|a| !a.is_empty())
}

/// The first `\bname\s*\(` in a line: the byte offset of its `(`.
fn call_at(line: &str, name: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(k) = line.get(from..).and_then(|s| s.find(name)) {
        let at = from + k;
        if mascc_stig_lang::js::word_boundary(line, at) {
            let rest = &line[at + name.len()..];
            let ws: usize = rest.chars().take_while(|c| mascc_stig_lang::js::is_space(*c)).map(char::len_utf8).sum();
            if rest[ws..].starts_with('(') {
                return Some(at + name.len() + ws);
            }
        }
        from = at + line[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

struct Adapt {
    uses: Vec<AdaptItem>,
    reads: Vec<AdaptItem>,
}

/// The changed symbols the work's own code uses, with its lines that use them (in the workspace after the sync) and
/// whether those still use the old version.
fn adapt_items(fp: &Fp, files: &Files, changes: &[ChangeAt], before: &dyn Fn(&str) -> Option<String>) -> Adapt {
    let mut uses = Vec::new();
    let mut reads = Vec::new();
    let mut texts: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut file_lines = |p: &str| -> Option<Vec<String>> {
        texts.entry(p.to_string()).or_insert_with(|| files.read(p).map(|t| t.split('\n').map(str::to_string).collect())).clone()
    };
    // The work's uses, in its files as they are after the sync.
    let refs = refs_of(files, &fp.mine);
    for ChangeAt { path: file, change: c, texts: def_texts } in changes {
        if !c.contract || matches!(c.kind, ChangeKind::Module | ChangeKind::Import | ChangeKind::Export) || c.status == Status::Added {
            continue;
        }
        let now = c.now.as_ref().map(|n| (n.sig.clone(), n.returns.clone()));
        let mut item = AdaptItem {
            symbol: c.qualname.clone(),
            path: file.clone(),
            change: match &c.advice {
                Some(a) if !a.is_empty() => format!("{}. {a}", c.text),
                _ => c.text.clone(),
            },
            now: now.clone(),
            sites: vec![],
            callers: None,
        };
        let mut use_lines: IndexMap<String, IndexSet<usize>> = IndexMap::new();
        for u in refs.uses(file, &c.qualname, &[Some(&def_texts.0), Some(&def_texts.1)]).into_iter().filter(|x| x.how == Resolution::Yes) {
            use_lines.entry(u.path.clone()).or_default().insert(u.line);
        }
        if !use_lines.is_empty() && matches!(c.kind, ChangeKind::Type | ChangeKind::Class) && c.status == Status::Changed && !c.qualname.contains('.') {
            // An interface, a type, a class: each of the work's lines that uses it, judged against the change.
            let from = before(file);
            let to = file_lines(file).map(|l| l.join("\n"));
            for (p, at) in &use_lines {
                let Some(lines) = file_lines(p) else { continue };
                let content = lines.join("\n");
                let mut at: Vec<usize> = at.iter().copied().collect();
                at.sort_unstable();
                for l in at {
                    let j = judge_use(file, from.as_deref(), to.as_deref(), &c.name, &ResolvedUse::new(p, &content, l));
                    if j.verdict == UseVerdict::Compatible {
                        continue;
                    }
                    if j.verdict == UseVerdict::Breaks && !j.use_.is_empty() {
                        item.change = format!("{}; your line {}", j.change, j.use_);
                    }
                    item.sites.push((format!("{p}:{l}"), if j.verdict == UseVerdict::Breaks { Some(true) } else { None }));
                }
            }
            uses.push(item);
        } else if !use_lines.is_empty() {
            let want = if c.status == Status::Removed {
                None
            } else if c.facets.contains(&ChangeFacet::Signature) {
                now.as_ref().and_then(|n| arity(&n.0))
            } else {
                None
            };
            // What it returns changed: a call that uses the value still expects the old one.
            let callee = callee_changes(file, std::slice::from_ref(c)).into_iter().find(|x| x.returns && x.params.is_none() && !x.removed);
            let def_text = if callee.is_some() { file_lines(file).map(|l| l.join("\n")) } else { None };
            for (p, at) in &use_lines {
                let Some(lines) = file_lines(p) else { continue };
                let uses_value: Option<HashSet<usize>> = callee.as_ref().map(|ce| {
                    call_sites(p, &lines.join("\n"), ce, &[def_text.as_deref()], None).into_iter().filter(|x| x.form == Form::Returns).map(|x| x.line).collect()
                });
                for (i, line) in lines.iter().enumerate() {
                    if !at.contains(&(i + 1)) {
                        continue;
                    }
                    let Some(paren) = call_at(line, &c.name) else { continue };
                    let mut old: Option<bool> = None;
                    if c.status == Status::Removed {
                        old = Some(true);
                    } else if let Some(w) = &want {
                        old = args_at(line, paren).map(|args| args.len() < w.required || (!w.varargs && args.len() > w.total));
                    }
                    if old != Some(true) && uses_value.as_ref().is_some_and(|s| s.contains(&(i + 1))) {
                        old = Some(true);
                    }
                    item.sites.push((format!("{p}:{}", i + 1), old));
                }
            }
            if !item.sites.is_empty() || c.status == Status::Removed {
                uses.push(item);
            } else if fp.read.contains(file) && interface_change(c) {
                reads.push(item);
            }
        } else if fp.read.contains(file) && interface_change(c) {
            reads.push(item);
        }
    }
    Adapt { uses, reads }
}

/// A file at a revision, or None (absent, or git failed).
fn git_at(cwd: &str, rev: &str, file: &str) -> Option<String> {
    let r = run(cwd, &["show", &format!("{rev}:{file}")]);
    (r.code == 0).then_some(r.out)
}

/// The second lander, in the other direction: functions the work changed itself that the target's new lines call in
/// the old form. `base`..`tip`: what the sync brings.
#[allow(clippy::too_many_arguments)]
fn caller_items(fp: &Fp, cwd: &str, files: &Files, base: &str, tip: &str, changed: &[String], target: &str, deadline: i64) -> Result<Vec<AdaptItem>, Fail> {
    let left = || (deadline - wall()).max(1);
    let show = |rev: &str, f: &str| -> Result<Option<String>, Fail> {
        let r = run_env(cwd, &["show", &format!("{rev}:{f}")], &[], Some(left()))?;
        Ok((r.code == 0).then_some(r.out))
    };
    let mut out = Vec::new();
    if !crate::symbols::ready() {
        return Ok(out);
    }
    let theirs: Vec<&String> = changed.iter().filter(|f| lang_for(f).is_some()).collect();
    if theirs.is_empty() {
        return Ok(out);
    }
    for f in &fp.wrote {
        let Some(lang) = lang_for(f) else { continue };
        let before = show(base, f)?;
        let Some(now) = files.read(f) else { continue };
        let Some(before) = before else { continue };
        let Some(diff) = symbol_diff(&before, &now, lang) else { continue };
        for c in callee_changes(f, &diff) {
            let mut sites: Vec<CallSite> = Vec::new();
            for p in &theirs {
                let Some(t) = show(tip, p)? else { continue };
                if !t.contains(&c.name) {
                    continue;
                }
                let had_text = show(base, p)?.unwrap_or_default();
                let had: HashSet<&str> = had_text.split('\n').map(trim).collect();
                let mut added = HashSet::new();
                for (i, l) in t.split('\n').enumerate() {
                    let tl = trim(l);
                    if !tl.is_empty() && !had.contains(tl) {
                        added.insert(i + 1);
                    }
                }
                sites.extend(call_sites(p, &t, &c, &[Some(&before), Some(&now)], Some(&added)).into_iter().filter(|x| x.form == Form::Old || x.form == Form::Returns));
            }
            if sites.is_empty() {
                continue;
            }
            out.push(AdaptItem {
                symbol: c.name.clone(),
                path: f.clone(),
                change: format!("you {}; {target} added calls of it that use the old form", change_words(&c)),
                now: None,
                sites: sites.iter().map(|x| (format!("{}:{}", x.path, x.line), Some(true))).collect(),
                callers: Some(sites.iter().map(|x| (x.path.clone(), x.line, x.text.clone())).collect()),
            });
        }
    }
    Ok(out)
}

/// A notification's record of the calls it listed.
fn caller_detail(items: &[AdaptItem], into: &mut Map<String, Value>) {
    if items.is_empty() {
        return;
    }
    let list: Vec<Value> = items
        .iter()
        .flat_map(|i| i.callers.iter().flatten().map(move |(p, l, t)| json!({ "path": p, "line": l, "text": t, "symbol": i.symbol })))
        .collect();
    into.insert("callers".into(), Value::Array(list));
}

/// After the merge: the callers' lines as they are in the workspace now.
fn relocate(items: &[AdaptItem], files: &Files) -> Vec<AdaptItem> {
    items
        .iter()
        .map(|it| {
            let callers: Vec<(String, usize, String)> = it
                .callers
                .iter()
                .flatten()
                .map(|(p, line, text)| {
                    let Some(t) = files.read(p) else { return (p.clone(), *line, text.clone()) };
                    let mut hits: Vec<usize> = t.split('\n').enumerate().filter(|(_, l)| trim(l) == text).map(|(i, _)| i + 1).collect();
                    hits.sort_by_key(|a| (*a as i64 - *line as i64).abs());
                    match hits.first() {
                        Some(&l) => (p.clone(), l, text.clone()),
                        None => (p.clone(), *line, text.clone()),
                    }
                })
                .collect();
            AdaptItem { sites: callers.iter().map(|(p, l, _)| (format!("{p}:{l}"), Some(true))).collect(), callers: Some(callers), ..it.clone() }
        })
        .collect()
}

// ---------------------------------------------------------------- the text

fn what_landed(landed: &[LandedWork], hits: &[String]) -> String {
    let named: Vec<&LandedWork> = landed.iter().filter(|l| l.files.iter().any(|f| hits.contains(f))).collect();
    let list: Vec<&LandedWork> = if named.is_empty() { landed.iter().collect() } else { named }.into_iter().take(3).collect();
    if list.is_empty() {
        if hits.is_empty() {
            return "new commits".into();
        }
        let more = if hits.len() > 3 { format!(" (+{} more)", hits.len() - 3) } else { String::new() };
        return format!("new commits that change {}{more}", hits.iter().take(3).cloned().collect::<Vec<_>>().join(", "));
    }
    let one = |l: &LandedWork| {
        let files: Vec<&String> = l.files.iter().filter(|f| hits.contains(f)).collect();
        let shown: Vec<String> = if files.is_empty() { l.files.iter().take(3).cloned().collect() } else { files.into_iter().take(3).cloned().collect() };
        let shown = shown.join(", ");
        format!("{}'s change to {}", l.agent, if shown.is_empty() { "other files".to_string() } else { shown })
    };
    let more = landed.len() - list.len();
    let tail = if more > 0 { format!(" (and {more} more landing{})", if more == 1 { "" } else { "s" }) } else { String::new() };
    format!("{}{tail}", list.iter().map(|l| one(l)).collect::<Vec<_>>().join(" and "))
}

fn at_list(xs: &[&(String, Option<bool>)]) -> String {
    let shown: Vec<&str> = xs.iter().take(MAX_SITES).map(|s| s.0.as_str()).collect();
    let more = if xs.len() > MAX_SITES { format!(" (+{} more)", xs.len() - MAX_SITES) } else { String::new() };
    format!("{}{more}", shown.join(", "))
}

fn item_lines(it: &AdaptItem, with_sites: bool) -> Vec<String> {
    let mut out = vec![format!("  {} ({}): {}", it.symbol, it.path, it.change)];
    let sig = it.now.as_ref().and_then(|n| code_line(&n.0));
    let ret = it.now.as_ref().and_then(|n| n.1.as_deref()).filter(|r| !r.is_empty()).and_then(|r| code_line(&r.split('\n').collect::<Vec<_>>().join("; ")));
    if let Some(s) = sig {
        out.push(format!("    Now: {s}"));
    }
    if let Some(r) = ret {
        out.push(format!("    Returns: {r}"));
    }
    if it.callers.is_some() {
        let all: Vec<&(String, Option<bool>)> = it.sites.iter().collect();
        out.push(format!("    The calls to update: {}. Update them in your work, or keep {} compatible.", at_list(&all), it.symbol));
        return out;
    }
    if with_sites && !it.sites.is_empty() {
        let old: Vec<&(String, Option<bool>)> = it.sites.iter().filter(|s| s.1 == Some(true)).collect();
        let unknown: Vec<&(String, Option<bool>)> = it.sites.iter().filter(|s| s.1.is_none()).collect();
        if !old.is_empty() {
            out.push(format!("    Your calls that still use the old version: {}", at_list(&old)));
        } else if !unknown.is_empty() {
            out.push(format!("    Your code that uses it (check it): {}", at_list(&unknown)));
        } else {
            out.push("    Your calls already match it.".into());
        }
    }
    out
}

fn fit(mut lines: Vec<String>) -> String {
    let mut text = lines.join("\n");
    while utf16_len(&text) > MAX_TEXT && lines.len() > 1 {
        lines.pop();
        text = lines.join("\n");
    }
    if utf16_len(&text) > MAX_TEXT {
        format!("{}…", mascc_stig_lang::js::slice_utf16_prefix(&text, MAX_TEXT - 1))
    } else {
        text
    }
}

/// The items a sync found: the work's uses, its reads, and the calls the target added of its own changes.
pub struct Items {
    pub uses: Vec<AdaptItem>,
    pub reads: Vec<AdaptItem>,
    pub callers: Vec<AdaptItem>,
}

fn must_adapt(uses: &[AdaptItem]) -> Vec<&AdaptItem> {
    uses.iter().filter(|u| u.sites.iter().any(|s| s.1 != Some(false))).collect()
}

/// After a sync: what changed and what the work must adapt (src/refresh.ts refreshedText).
pub fn refreshed_text(target: &str, landed: &[LandedWork], hits: &[String], a: &Items, dirty: bool, reread: &[String], told: bool) -> (String, &'static str) {
    let again = if reread.is_empty() {
        String::new()
    } else {
        let more = if reread.len() > 3 { format!(" (+{} more)", reread.len() - 3) } else { String::new() };
        format!(" Read {}{more} again before you edit {}.", reread.iter().take(3).cloned().collect::<Vec<_>>().join(", "), if reread.len() == 1 { "it" } else { "them" })
    };
    let adapt = must_adapt(&a.uses);
    let head = if !adapt.is_empty() {
        "Your code still uses the old version; update it:"
    } else {
        "It adds calls of code you changed that use the old form; update them in your work, or keep that code compatible:"
    };
    let kept = if dirty { " (your uncommitted changes are kept)" } else { "" };
    let uses_names = || a.uses.iter().take(3).map(|u| u.symbol.clone()).collect::<Vec<_>>().join(", ");
    if told {
        let lead = format!("mascc merged {target} into this workspace, as announced{kept}.{again}");
        if !adapt.is_empty() || !a.callers.is_empty() {
            let mut lines = vec![format!("{lead} {head}")];
            for it in adapt.iter().copied().chain(a.callers.iter()).take(MAX_ITEMS) {
                lines.extend(site_lines(it));
            }
            return (fit(lines), "high");
        }
        if !a.uses.is_empty() {
            return (fit(vec![format!("{lead} Your calls of {} already match it.", uses_names())]), "low");
        }
        return (fit(vec![format!("{lead} Nothing you wrote depends on what it changed.")]), "low");
    }
    let lead = format!("mascc merged {target} into this workspace{kept}. It brings {}.{again}", what_landed(landed, hits));
    if !adapt.is_empty() || !a.callers.is_empty() {
        let mut lines = vec![format!("{lead} {head}")];
        for it in adapt.iter().copied().chain(a.callers.iter()).take(MAX_ITEMS) {
            lines.extend(item_lines(it, true));
        }
        return (fit(lines), "high");
    }
    if !a.uses.is_empty() {
        return (fit(vec![format!("{lead} Your calls of {} already match it.", uses_names())]), "low");
    }
    if !a.reads.is_empty() {
        let mut lines = vec![format!("{lead} You read code it changed; nothing you wrote uses it yet:")];
        for it in a.reads.iter().take(MAX_ITEMS) {
            lines.extend(item_lines(it, false));
        }
        return (fit(lines), "medium");
    }
    (fit(vec![format!("{lead} Nothing you wrote depends on what it changed.")]), "low")
}

/// The sync digest (`signals.sync_digest`): the sync's text, then the envelope of each landed work it
/// brings (those that change files the work touched first, at most three): who (its agent, its user when another,
/// its workspace and branch), why (its task, its newest commit's subject), and that it landed.
fn digest_text(db: &SqliteStore, ctx: &RepoContext, txn: &TxnRow, text: &str, landed: &[LandedWork], hits: &[String]) -> StoreResult<String> {
    let mut list: Vec<&LandedWork> = landed.iter().filter(|l| l.files.iter().any(|f| hits.contains(f))).collect();
    list.extend(landed.iter().filter(|l| !l.files.iter().any(|f| hits.contains(f))));
    let mine = crate::privacy::user_of_workspace(db, &txn.workspace.id)?;
    let cwd = ctx.cwd();
    let mut lines = vec![text.to_string()];
    for l in list.into_iter().take(3) {
        let Some(t) = db.get_txn(l.txn_id)? else { continue };
        let mut who: Vec<String> = vec![];
        let theirs = crate::privacy::user_of_workspace(db, &t.workspace.id)?;
        if theirs != mine {
            who.push(format!("user {theirs}"));
        }
        if let Some(l) = mascc_stig_git::attached::name_at(t.locator()) {
            who.push(l);
        } else if !t.locator().is_empty() {
            who.push(format!("workspace {}", mascc_stig_lang::js::posix::basename(t.locator())));
        }
        if let Some(b) = &t.branch {
            who.push(format!("branch {b}"));
        }
        let mut why: Vec<String> = vec![];
        // An attached work's task key is its host's: its labels name it. An opaque key (a ULID) names nothing.
        if let Some(k) = t.task_key.as_ref().filter(|k| t.workspace.kind != mascc_stig_core::workspace::ATTACHED && !crate::peek::opaque_id(k)) {
            why.push(format!("task \"{k}\""));
        }
        let cand: Option<String> = db.one::<Option<String>>("SELECT candidate FROM commit_rec WHERE txn_id = ? AND result = 'landed' ORDER BY id DESC LIMIT 1", [t.id])?.flatten();
        let subject = cand.as_deref().and_then(|c| {
            mascc_stig_git::git::git_maybe(&cwd, &["log", "-1", "--format=%s", &format!("{c}^2")]).or_else(|| mascc_stig_git::git::git_maybe(&cwd, &["log", "-1", "--format=%s", c]))
        });
        if let Some(s) = subject.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            why.push(format!("last commit \"{s}\""));
        }
        let files = l.files.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        lines.push(format!("  {} ({}): {}{}landed{}", l.agent, who.join(", "), why.join(", "), if why.is_empty() { "" } else { "; " }, if files.is_empty() { String::new() } else { format!(", changing {files}") }));
    }
    Ok(fit(lines))
}

/// An item's lines that still use the old version (or that use it, when mascc can't tell), without the new code.
fn site_lines(it: &AdaptItem) -> Vec<String> {
    if it.callers.is_some() {
        let all: Vec<&(String, Option<bool>)> = it.sites.iter().collect();
        return vec![format!("  {} ({}): {}: {}. Update them, or keep {} compatible.", it.symbol, it.path, it.change, at_list(&all), it.symbol)];
    }
    let old: Vec<&(String, Option<bool>)> = it.sites.iter().filter(|s| s.1 == Some(true)).collect();
    let unknown: Vec<&(String, Option<bool>)> = it.sites.iter().filter(|s| s.1.is_none()).collect();
    let xs = if !old.is_empty() { &old } else { &unknown };
    let at = at_list(xs);
    vec![format!(
        "  {} ({}): {}: {}",
        it.symbol,
        it.path,
        if !old.is_empty() { "your calls that still use the old version" } else { "your code that uses it (check it)" },
        if at.is_empty() { "none found".to_string() } else { at }
    )]
}

/// What the agent is told when mascc couldn't bring the target in: why, and what to run.
pub fn couldnt_sentence(target: &str, why: &str, again: bool) -> String {
    format!(
        "mascc couldn't merge {target} into your workspace{}: {why}; {}run `git merge --autostash {target}`.",
        if again { " yet" } else { "" },
        if again { "it tries again at the next step, or " } else { "" }
    )
}

/// A relevant sync that mascc will try again at the next step: what changed, now, with the code.
pub fn pending_text(target: &str, landed: &[LandedWork], hits: &[String], why: &str, a: &Items) -> (String, &'static str) {
    let mut lines = vec![format!("{target} now has {}. {}", what_landed(landed, hits), couldnt_sentence(target, why, true))];
    let adapt = must_adapt(&a.uses);
    let n_uses = a.uses.len();
    let all: Vec<(&AdaptItem, bool)> = a.callers.iter().map(|x| (x, false)).chain(a.uses.iter().map(|x| (x, true))).chain(a.reads.iter().map(|x| (x, false))).collect();
    let _ = n_uses;
    for (it, is_use) in all.into_iter().take(MAX_ITEMS) {
        lines.extend(item_lines(it, is_use));
    }
    (fit(lines), if !adapt.is_empty() || !a.callers.is_empty() { "high" } else { "medium" })
}

/// What the agent updates, by the kind of the changed files its work read or wrote (`hits`), else of every file the
/// landed works changed: "calls" for code, "links and references" for pages, "uses of those settings" for settings.
fn update_of(landed: &[LandedWork], hits: &[String]) -> &'static str {
    if hits.is_empty() {
        mascc_stig_lang::names::update_what(landed.iter().flat_map(|l| l.files.iter().map(String::as_str)))
    } else {
        mascc_stig_lang::names::update_what(hits.iter().map(String::as_str))
    }
}

/// When mascc can't (or may not) merge: the advice of `advise`, with why and the files.
pub fn advise_text(target: &str, landed: &[LandedWork], hits: &[String], why: &str, files: &[String], items: &[&AdaptItem]) -> String {
    let where_ = if files.is_empty() {
        String::new()
    } else {
        let more = if files.len() > 5 { format!(" (+{} more)", files.len() - 5) } else { String::new() };
        format!(" in {}{more}", files.iter().take(5).cloned().collect::<Vec<_>>().join(", "))
    };
    let mut lines = vec![format!(
        "{target} now has {}. mascc couldn't merge {target} into your workspace: {why}{where_}; run `git merge --autostash {target}`{} and update your {}.",
        what_landed(landed, hits),
        if files.is_empty() { "" } else { ", resolve the conflicts," },
        update_of(landed, hits)
    )];
    for it in items.iter().take(MAX_ITEMS) {
        lines.extend(item_lines(it, false));
    }
    fit(lines)
}

// ---------------------------------------------------------------- the whole step

/// How a sync runs.
#[derive(Debug, Clone)]
pub struct RefreshOptions<'a> {
    pub workspace: &'a Workspace,
    pub session: Option<&'a str>,
    /// The hook's call (its own in-flight row is not "another call").
    pub call_id: Option<i64>,
    pub mode: RefreshMode,
    /// An automatic sync: only when relevant, and the text is queued as a warning. Explicit (txn.sync()): always tried.
    pub automatic: bool,
    /// `signals.sync_digest`: the sync's text is one digest for the agent, in the envelope form, queued also for an
    /// explicit sync (the harness's `sync()`), and delivered whatever the delivery levels say.
    pub digest: bool,
    pub now: i64,
    /// When the budget runs out (wall-clock ms).
    pub deadline: i64,
    /// A workspace on another machine (a joined clone): the coordinator judges from its published state, with git in
    /// its own checkout, and the merge is made on the workspace's machine (spec/grpc.md "The forwarding process").
    pub elsewhere: Option<Elsewhere>,
}

/// A sync of a workspace on another machine, in two steps.
#[derive(Debug, Clone, PartialEq)]
pub enum Elsewhere {
    /// Judge whether the merge is due; stop before it, recording nothing: the result is skipped, reason
    /// in_progress_op, detail [`MERGE_ELSEWHERE`]. Every other result is final, as on this machine.
    Judge,
    /// The workspace's machine made the merge (`outcome`; `dirty`: it has uncommitted changes after it): record it, and
    /// queue its warning, as after a merge on this machine.
    Merged { outcome: SyncOutcome, dirty: bool },
}

/// The detail of [`Elsewhere::Judge`]'s result when the merge is due.
pub const MERGE_ELSEWHERE: &str = "the merge is made on the workspace's machine";

/// The detail of the result of a sync of a workspace on another machine whose HEAD has not reached this machine yet:
/// nothing is judged or recorded, it is judged again at a later event.
pub const NOT_PUBLISHED: &str = "the workspace's HEAD is not published yet";

fn skipped(reason: SkipReason, target: &str, detail: impl Into<String>, t0: i64, files: Vec<String>, text: Option<String>) -> SyncResult {
    SyncResult::Skipped { reason, target: Some(target.to_string()), files, detail: detail.into(), text, ms: wall() - t0 }
}

fn base_detail(target: &str, tip: &str, automatic: bool) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("origin".into(), json!("mascc"));
    m.insert("target".into(), json!(target));
    m.insert("tip".into(), json!(tip));
    m.insert("automatic".into(), json!(automatic));
    m
}

fn with(mut m: Map<String, Value>, kv: Vec<(&str, Value)>) -> Value {
    for (k, v) in kv {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

pub(crate) fn mark_superseded(db: &SqliteStore, ids: &[i64], now: i64, why: &str) -> StoreResult<()> {
    let mut st = db.conn().prepare_cached(&format!(
        "UPDATE notification SET delivered_at = ?, detail_json = json_set(COALESCE(detail_json, '{{}}'), '$.superseded', '{why}') WHERE id = ? AND delivered_at IS NULL"
    ))?;
    for id in ids {
        st.execute(params![now, id])?;
    }
    Ok(())
}

/// Consider bringing `due.target` into the work's workspace, and do it when it is safe. Runs git: call it outside the
/// store's write transaction (it opens short ones of its own to record what it did).
pub fn refresh_work(db: &SqliteStore, ctx: &RepoContext, due: &RefreshTarget, o: &RefreshOptions) -> StoreResult<SyncResult> {
    match sync_work(db, ctx, due, o)? {
        (_, Some(u)) => Err(u.error),
        (r, None) => Ok(r),
    }
}

/// A sync that merged, but whose record (its `refresh` event, and the message queued for the agent) the store refused
/// (its write lock stayed busy): the workspace has the target, and only this result says so.
#[derive(Debug)]
pub struct Unqueued {
    /// The sync's message for the agent, and its severity, as the queued notice would have had them.
    pub text: String,
    pub severity: String,
    pub error: StoreError,
    /// What the store would have recorded: see [`SyncRecord::defer`].
    pub record: SyncRecord,
}

/// What a sync that merged records in the store: its `refresh` event, the advice it answered (marked superseded), and
/// its message for the agent. A record the store refused can be kept in the state directory and recorded at a later
/// event ([`SyncRecord::defer`], [`record_deferred`]), with the message marked delivered where the hook showed it.
#[derive(Debug, Clone)]
pub struct SyncRecord {
    txn_id: i64,
    ts: i64,
    detail: Value,
    answered: Vec<i64>,
    now: i64,
    notice: Option<NewNotification>,
    /// Where the hook showed the message: (the time, its call, the hook's run time in ms).
    shown: Option<(i64, Option<i64>, i64)>,
}

/// The directory of records the store refused, in the state directory.
const DEFERRED_DIR: &str = "sync-unrecorded";

impl SyncRecord {
    /// Record it, inside the caller's store transaction.
    fn apply(&self, db: &SqliteStore) -> StoreResult<()> {
        db.insert_txn_event(self.txn_id, "refresh", self.ts, Some(&self.detail))?;
        mark_superseded(db, &self.answered, self.now, "refresh")?;
        if let Some(n) = &self.notice {
            db.enqueue_notification(n)?;
            if let Some((at, call, hook_ms)) = self.shown {
                db.conn().execute(
                    "UPDATE notification SET delivered_at = ?, delivered_call = ?, hook_ms = ? WHERE dedupe_key = ? AND delivered_at IS NULL",
                    params![at, call, hook_ms, n.dedupe_key],
                )?;
            }
        }
        Ok(())
    }

    /// Keep it in `data_dir` for [`record_deferred`], its message shown to the agent at `at` with call `call`, by a
    /// hook that has run `hook_ms`.
    pub fn defer(mut self, data_dir: &Path, at: i64, call: Option<i64>, hook_ms: i64) -> std::io::Result<()> {
        self.shown = Some((at, call, hook_ms));
        self.keep(data_dir)
    }

    /// Keep it in `data_dir` for [`record_deferred`], its message not shown yet: queued when it is recorded, and
    /// delivered as the store would have delivered it (the SDK's sync, a clone's forwarded sync).
    pub fn keep(self, data_dir: &Path) -> std::io::Result<()> {
        let dir = data_dir.join(DEFERRED_DIR);
        std::fs::create_dir_all(&dir)?;
        let n = self.notice.as_ref().map(|n| {
            json!({
                "recipient_session": n.recipient_session, "recipient_txn": n.recipient_txn, "kind": n.kind, "severity": n.severity,
                "path": n.path, "message": n.message, "detail_json": n.detail_json, "dedupe_key": n.dedupe_key, "created_at": n.created_at,
            })
        });
        let v = json!({
            "txn": self.txn_id, "ts": self.ts, "detail": self.detail, "answered": self.answered, "now": self.now, "notice": n,
            "shown": self.shown.map(|(a, c, h)| json!([a, c, h])),
        });
        let name = format!("{}-{}.json", self.txn_id, self.ts);
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&tmp, stringify(&v))?;
        std::fs::rename(&tmp, dir.join(name))
    }

    fn from_json(v: &Value) -> Option<SyncRecord> {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let notice = match v.get("notice") {
            Some(n) if n.is_object() => Some(NewNotification {
                recipient_session: s(n, "recipient_session")?,
                recipient_txn: n.get("recipient_txn").and_then(Value::as_i64),
                source_session: None,
                source_txn: None,
                source_call: None,
                kind: s(n, "kind")?,
                severity: s(n, "severity")?,
                path: s(n, "path"),
                message: s(n, "message")?,
                detail_json: s(n, "detail_json"),
                dedupe_key: s(n, "dedupe_key")?,
                coalesce_key: None,
                created_at: n.get("created_at")?.as_i64()?,
            }),
            _ => None,
        };
        let shown = v.get("shown").and_then(Value::as_array).and_then(|a| Some((a.first()?.as_i64()?, a.get(1).and_then(Value::as_i64), a.get(2)?.as_i64()?)));
        Some(SyncRecord {
            txn_id: v.get("txn")?.as_i64()?,
            ts: v.get("ts")?.as_i64()?,
            detail: v.get("detail")?.clone(),
            answered: v.get("answered")?.as_array()?.iter().filter_map(Value::as_i64).collect(),
            now: v.get("now")?.as_i64()?,
            notice,
            shown,
        })
    }
}

/// The claims [`record_deferred`] made in this process (each claimed file's name is new).
static CLAIMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Record the syncs whose record the store refused ([`SyncRecord::defer`]), each in its own transaction, oldest first;
/// a record recorded (or unreadable) is removed. Cheap when there is none (one directory read). Stops at the first
/// error (a busy store): the rest wait for a later call.
pub fn record_deferred(db: &SqliteStore, data_dir: &Path) -> StoreResult<()> {
    let dir = data_dir.join(DEFERRED_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else { return Ok(()) };
    let mut files: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    // Not one being written (`.<name>.<pid>`) or claimed (`.claimed-…`).
    files.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| !n.starts_with('.')));
    files.sort();
    for f in files {
        // Claimed first (a rename): the hook, the SDK and forwarded events of one store record each record once.
        let Some(name) = f.file_name().and_then(|n| n.to_str()) else { continue };
        let claimed = dir.join(format!(".claimed-{}-{}-{name}", std::process::id(), CLAIMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        if std::fs::rename(&f, &claimed).is_err() {
            continue; // another caller has it
        }
        let rec = std::fs::read_to_string(&claimed).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| SyncRecord::from_json(&v));
        if let Some(r) = rec {
            if let Err(e) = db.with_tx(|db| r.apply(db)) {
                let _ = std::fs::rename(&claimed, &f); // for a later call
                return Err(e);
            }
        }
        let _ = std::fs::remove_file(&claimed);
    }
    Ok(())
}

/// [`refresh_work`], except when the sync merged and the store then refused to record it: the merge's result, with
/// what was not queued (the hook tells the agent itself, spec/hooks.md §5), instead of the store's error.
pub fn sync_work(db: &SqliteStore, ctx: &RepoContext, due: &RefreshTarget, o: &RefreshOptions) -> StoreResult<(SyncResult, Option<Unqueued>)> {
    let mut unqueued = None;
    let r = sync_inner(db, ctx, due, o, &mut unqueued)?;
    Ok((r, unqueued))
}

#[allow(clippy::type_complexity)]
fn sync_inner(db: &SqliteStore, ctx: &RepoContext, due: &RefreshTarget, o: &RefreshOptions, unqueued: &mut Option<Unqueued>) -> StoreResult<SyncResult> {
    let t0 = wall();
    let elsewhere = o.elsewhere.is_some();
    let merged_elsewhere = matches!(o.elsewhere, Some(Elsewhere::Merged { .. }));
    let ws_files = Files::of(o.workspace, elsewhere);
    let git_cwd = if elsewhere { ctx.cwd() } else { o.workspace.locator.clone() };
    let txn = &due.txn;
    let (target, tip) = (due.target.as_str(), due.tip.as_str());
    let record = |kind: &str, detail: Value| -> StoreResult<()> { db.with_tx(|db| db.insert_txn_event(txn.id, kind, mascc_stig_core::clock::now_ms(), Some(&detail))) };
    let base = || base_detail(target, tip, o.automatic);
    let head_v = || json!(due.head);
    // A git worktree no longer linked to the repository: said so, once per way it is broken, instead of a git step's
    // failure.
    if let Some(b) = (!elsewhere).then(|| mascc_stig_check::workspaces::broken(ctx, o.workspace, Some(target))).flatten() {
        record("refresh_skip", with(base(), vec![("head", head_v()), ("reason", json!("workspace_broken")), ("why", json!(b.why)), ("detail", json!(b.sentence))]))?;
        db.with_tx(|db| tell_broken(db, txn, o.session, &b, o.now))?;
        return Ok(skipped(SkipReason::Failed, target, b.sentence, t0, vec![], None));
    }
    if let Some(blocked) = refresh_blocked(db, o.mode, o.workspace, Some(target), o.session, o.now).map_err(other)? {
        record("refresh_skip", with(base(), vec![("head", head_v()), ("reason", json!("policy")), ("detail", json!(blocked))]))?;
        return Ok(skipped(SkipReason::Policy, target, blocked, t0, vec![], None));
    }
    let Some(h) = due.head.clone() else { return Ok(skipped(SkipReason::Failed, target, "no commit checked out", t0, vec![], None)) };
    // A workspace on another machine whose HEAD has not reached this machine yet (a commit not published yet): judged
    // at a later event, once its state with that commit is published. Nothing to record yet.
    if elsewhere && !mascc_stig_git::git::has_object(&git_cwd, &format!("{h}^{{commit}}")) {
        return Ok(skipped(SkipReason::InProgressOp, target, NOT_PUBLISHED, t0, vec![], None));
    }
    // No time left before any git step (a budget of 0, or a hook that used it all): not started. Decided here, not by
    // whichever git read first misses a deadline of 1 ms, so that the outcome and its words don't depend on how fast
    // git starts on this machine.
    if wall() >= o.deadline {
        return budget_skip(db, o, txn, target, tip, &h, &[], None, t0);
    }
    // The tip in the workspace (a clone fetches it from the remote): what follows judges and merges it there.
    if let Some(kind) = mascc_stig_git::kinds::of(o.workspace).filter(|_| !elsewhere) {
        if let Err(e) = kind.fetch(o.workspace, tip, target, o.deadline) {
            record("refresh_skip", with(base(), vec![("head", json!(h)), ("reason", json!("failed")), ("detail", json!(e))]))?;
            return Ok(skipped(SkipReason::Failed, target, e, t0, vec![], None));
        }
    }
    let wt = git_cwd.as_str();
    // Whether it concerns the work first (git reads only: safe while a tool call runs).
    let left = || (o.deadline - wall()).max(1);
    let pre = (|| -> Result<Result<(String, Fp, Relevance, Vec<AdaptItem>), SyncResult>, Fail> {
        if run_env(wt, &["merge-base", "--is-ancestor", tip, &h], &[], Some(left()))?.code == 0 {
            // The agent brought it in itself: advice to wait for mascc's merge is answered.
            let mut answered = held_advice(db, txn.id, &h, wt).map_err(|e| Fail::Step(e.to_string()))?;
            answered.extend(superseded(db, txn.id, &h, wt).map_err(|e| Fail::Step(e.to_string()))?);
            if !answered.is_empty() {
                db.with_tx(|db| mark_superseded(db, &answered, o.now, "merged")).map_err(|e| Fail::Step(e.to_string()))?;
            }
            let d = format!("the workspace already has {target}");
            record("refresh_skip", with(base(), vec![("head", json!(h)), ("reason", json!("no_change")), ("detail", json!(d))])).map_err(|e| Fail::Step(e.to_string()))?;
            return Ok(Err(skipped(SkipReason::NoChange, target, d, t0, vec![], None)));
        }
        let mb = must(run_env(wt, &["merge-base", &h, tip], &[], Some(left()))?, "merge-base")?;
        let fp = footprint(db, txn.id, wt, &ws_files, &mb).map_err(|e| Fail::Step(e.to_string()))?;
        let mut rel = relevance_of(&fp, wt, &mb, tip, o.deadline)?;
        // The target added calls of code this work changed, in the old form: the work must update them.
        let callers = caller_items(&fp, wt, &ws_files, &mb, tip, &rel.changed, target, o.deadline)?;
        if !callers.is_empty() {
            rel.relevant = true;
        }
        Ok(Ok((mb, fp, rel, callers)))
    })();
    let (mb, fp, rel, callers) = match pre {
        Ok(Ok(x)) => x,
        Ok(Err(r)) => return Ok(r),
        Err(Fail::Budget) => return budget_skip(db, o, txn, target, tip, &h, &[], None, t0),
        Err(Fail::Step(m)) => {
            record("refresh_skip", with(base(), vec![("head", json!(h)), ("reason", json!("failed")), ("detail", json!(m))]))?;
            return Ok(skipped(SkipReason::Failed, target, m, t0, vec![], None));
        }
    };
    // Advice about this landing that waits for the sync: the agent was warned about the change while it was being made.
    let held = held_advice(db, txn.id, tip, wt)?;
    if o.automatic && !rel.relevant && held.is_empty() {
        let changed: Vec<Value> = rel.changed.iter().take(200).map(|c| json!(c)).collect();
        record("refresh_skip", with(base(), vec![("head", json!(h)), ("reason", json!("not_relevant")), ("access", json!(max_access(db, txn.id)?)), ("changed", Value::Array(changed))]))?;
        return Ok(skipped(SkipReason::NotRelevant, target, format!("nothing that changed on {target} concerns this work"), t0, vec![], None));
    }
    let landed = landed_works(db, wt, txn.id, &mb, tip, &rel.changed, txn.began_rev.unwrap_or(0))?;
    let items = || -> Items {
        let a = adapt_items(&fp, &ws_files, &rel.changes, &|f| git_at(wt, &mb, f));
        Items { uses: a.uses, reads: a.reads, callers: callers.clone() }
    };
    let hit0 = rel.hits.first().cloned();
    let ctx_q = Queue { db, txn, session: o.session, target, now: o.now };

    // Tried again at the next step; meanwhile the agent is told what changed, at once.
    let retry = |reason: SkipReason, detail: &str, why: &str, extra: Vec<(&str, Value)>| -> StoreResult<SyncResult> {
        let said = if o.automatic { Some(pending_text(target, &landed, &rel.hits, why, &items())) } else { None };
        let mut kv = vec![("head", json!(h)), ("reason", json!(reason.as_str())), ("detail", json!(detail)), ("retry", json!(true))];
        kv.extend(extra);
        if said.is_some() {
            kv.push(("advised", json!(true)));
        }
        record("refresh_skip", with(base(), kv))?;
        if let Some((text, sev)) = &said {
            db.with_tx(|_| advise(&ctx_q, text, sev, reason.as_str(), tip, &callers, hit0.as_deref(), &held))?;
        }
        Ok(skipped(reason, target, detail, t0, vec![], said.map(|s| s.0)))
    };

    let Some(kind) = mascc_stig_git::kinds::of(o.workspace) else {
        return Ok(skipped(SkipReason::Failed, target, format!("no workspace kind {}", o.workspace.kind), t0, vec![], None));
    };
    if let Some(op) = kind.busy(o.workspace).filter(|_| !elsewhere) {
        return retry(SkipReason::InProgressOp, &format!("{op} is in progress"), &format!("{op} is in progress in it"), vec![]);
    }
    let running = |tool: &Option<String>| match tool {
        Some(t) => format!("a {t} call is still running in it"),
        None => "another tool call is still running in it".into(),
    };
    if let Some((tool, _)) = if merged_elsewhere { None } else { call_in_flight(db, &o.workspace.id, o.call_id, o.now)? } {
        return retry(SkipReason::InProgressOp, IN_FLIGHT, &running(&tool), vec![("busy", json!(tool))]);
    }
    // A shell the agent runs in the background (its call ended at once, the shell did not) holds the sync back as a
    // call in flight does, until mascc learns it ended or its bound passes (spec/hooks.md §4). Looked at after the
    // calls: the hook records the shell before it ends its call.
    let shell = || if elsewhere { None } else { inflight::running_shell_at(&o.workspace.locator, mascc_stig_core::clock::wall_ms()) };
    if let Some(s) = shell() {
        return retry(SkipReason::InProgressOp, inflight::BACKGROUND_SHELL, &inflight::shell_text(&s), vec![("busy", json!("Bash"))]);
    }
    // Asked again right before the merge writes: a call that started while the merge was being worked out (a parallel
    // call of this session running `git merge`, say) holds it back too. A store that can't be read holds it back.
    // (busy, why) of what held it.
    let started: std::cell::RefCell<Option<(Option<String>, String)>> = std::cell::RefCell::new(None);
    let hold = || match call_in_flight(db, &o.workspace.id, o.call_id, o.now) {
        Ok(None) => {
            let s = shell()?;
            *started.borrow_mut() = Some((Some("Bash".into()), inflight::shell_text(&s)));
            Some(inflight::BACKGROUND_SHELL.to_string())
        }
        Ok(Some((tool, _))) => {
            *started.borrow_mut() = Some((tool.clone(), running(&tool)));
            Some(IN_FLIGHT.to_string())
        }
        Err(e) => Some(format!("{IN_FLIGHT}? ({e})")),
    };

    let r = match &o.elsewhere {
        None => kind.sync(o.workspace, tip, target, o.deadline, &hold),
        Some(Elsewhere::Judge) => return Ok(skipped(SkipReason::InProgressOp, target, MERGE_ELSEWHERE, t0, vec![], None)),
        Some(Elsewhere::Merged { outcome, .. }) => outcome.clone(),
    };
    let (from, head, fast_forward, files) = match r {
        SyncOutcome::Merged { from, head, fast_forward, files } => {
            // Test only: the store stays busy from here on, as it can under load once the merge is made.
            if mascc_stig_core::env::env_var("MASCC_TEST_BUSY_AFTER").as_deref() == Some("sync") {
                mascc_stig_store::inject_busy(true);
            }
            (from, head, fast_forward, files)
        }
        SyncOutcome::Skipped { reason: SkipReason::Budget, .. } => {
            let again = |n: i64| retry(SkipReason::Budget, "it would not finish within the time budget", "mascc ran out of time for it", vec![("budgetSkips", json!(n))]);
            return budget_skip(db, o, txn, target, tip, &h, &landed, Some(&again), t0);
        }
        SyncOutcome::Skipped { reason: SkipReason::InProgressOp, detail, .. } => {
            return match started.into_inner() {
                Some((tool, why)) => retry(SkipReason::InProgressOp, &detail, &why, vec![("busy", json!(tool))]),
                None => retry(SkipReason::InProgressOp, &detail, &detail, vec![]),
            };
        }
        SyncOutcome::Skipped { reason: SkipReason::NoChange, detail, .. } => {
            record("refresh_skip", with(base(), vec![("head", json!(h)), ("reason", json!("no_change")), ("detail", json!(detail))]))?;
            return Ok(skipped(SkipReason::NoChange, target, detail, t0, vec![], None));
        }
        SyncOutcome::Skipped { reason, files, detail } => {
            let it = items();
            let why = if reason == SkipReason::NotClean { format!("the merge would conflict ({detail})") } else { format!("a git step failed ({detail})") };
            let all: Vec<&AdaptItem> = it.callers.iter().chain(it.uses.iter()).chain(it.reads.iter()).collect();
            let text = advise_text(target, &landed, &rel.hits, &why, &files, &all);
            let fl: Vec<Value> = files.iter().map(|f| json!(f)).collect();
            record("refresh_skip", with(base(), vec![("head", json!(h)), ("reason", json!(reason.as_str())), ("detail", json!(detail)), ("files", Value::Array(fl))]))?;
            if o.automatic || o.digest {
                db.with_tx(|_| advise(&ctx_q, &text, "high", reason.as_str(), tip, &callers, hit0.as_deref(), &held))?;
            }
            return Ok(skipped(reason, target, detail, t0, files, Some(text)));
        }
    };

    let dirty = match &o.elsewhere {
        Some(Elsewhere::Merged { dirty, .. }) => *dirty,
        _ => !run(wt, &["status", "--porcelain", "--untracked-files=no"]).out.is_empty(),
    };
    let base_items = items();
    let it = Items { uses: base_items.uses, reads: base_items.reads, callers: relocate(&callers, &ws_files) };
    let told = told_before(db, txn.id, &head, wt)?;
    let reread: Vec<String> = files.iter().filter(|f| fp.read.contains(*f)).cloned().collect();
    let (text, severity) = refreshed_text(target, &landed, &rel.hits, &it, dirty, &reread, told);
    let text = if o.digest { digest_text(db, ctx, txn, &text, &landed, &rel.hits)? } else { text };
    let answered = superseded(db, txn.id, &head, wt)?;
    let ms = wall() - t0;
    let mut d = base();
    d.insert("from".into(), json!(mb));
    d.insert("to".into(), json!(tip));
    d.insert("head".into(), json!(head));
    d.insert("prev_head".into(), json!(from));
    d.insert("fast_forward".into(), json!(fast_forward));
    d.insert("files".into(), json!(files.iter().take(200).collect::<Vec<_>>()));
    d.insert("ms".into(), json!(ms));
    d.insert("landed".into(), json!(landed.iter().map(|l| l.txn_id).collect::<Vec<_>>()));
    d.insert("adapt".into(), json!(it.uses.iter().map(|u| u.symbol.clone()).collect::<Vec<_>>()));
    if told {
        d.insert("told".into(), json!(true));
    }
    let notice = if o.automatic || o.digest {
        let mut extra = Map::new();
        if o.digest {
            extra.insert("digest".into(), json!(true));
        }
        extra.insert("landed".into(), json!(landed.iter().map(|l| l.txn_id).collect::<Vec<_>>()));
        extra.insert("adapt".into(), Value::Array(it.uses.iter().map(AdaptItem::to_json).collect()));
        caller_detail(&it.callers, &mut extra);
        notice(&ctx_q, &head, "refreshed", &text, severity, extra, hit0.as_deref())?
    } else {
        None
    };
    let record = SyncRecord { txn_id: txn.id, ts: mascc_stig_core::clock::now_ms(), detail: Value::Object(d), answered, now: o.now, notice, shown: None };
    // The merge is made, and git keeps it: a store that refused to record it must not hide it from the agent.
    if let Err(error) = db.with_tx(|db| record.apply(db)) {
        *unqueued = Some(Unqueued { text: text.clone(), severity: severity.to_string(), error, record });
    }
    Ok(SyncResult::Merged { target: target.to_string(), from, head, tip: tip.to_string(), fast_forward, files, landed, adapt: it.uses, text, ms })
}

#[allow(clippy::too_many_arguments)]
fn budget_skip(
    db: &SqliteStore, o: &RefreshOptions, txn: &TxnRow, target: &str, tip: &str, h: &str, landed: &[LandedWork], retry: Option<&dyn Fn(i64) -> StoreResult<SyncResult>>, t0: i64,
) -> StoreResult<SyncResult> {
    let record = |detail: Value| -> StoreResult<()> { db.with_tx(|db| db.insert_txn_event(txn.id, "refresh_skip", mascc_stig_core::clock::now_ms(), Some(&detail))) };
    let base = || base_detail(target, tip, o.automatic);
    let last = last_check(db, txn.id)?;
    let prev = last
        .as_ref()
        .filter(|l| l.get("tip").and_then(Value::as_str) == Some(tip) && l.get("head").and_then(Value::as_str) == Some(h))
        .and_then(|l| l.get("budgetSkips").and_then(Value::as_i64))
        .unwrap_or(0);
    let n = prev + 1;
    let detail = "it would not finish within the time budget";
    // Twice more at later boundaries; then the advice to merge, once.
    if n < 3 {
        if let Some(r) = retry {
            return r(n);
        }
        record(with(base(), vec![("head", json!(h)), ("reason", json!("budget")), ("budgetSkips", json!(n)), ("retry", json!(true))]))?;
        return Ok(skipped(SkipReason::Budget, target, detail, t0, vec![], None));
    }
    record(with(base(), vec![("head", json!(h)), ("reason", json!("budget")), ("budgetSkips", json!(n)), ("retry", json!(false))]))?;
    let text = if o.automatic { Some(advise_text(target, landed, &[], "it could not be done within the time budget", &[], &[])) } else { None };
    if let Some(t) = &text {
        let q = Queue { db, txn, session: o.session, target, now: o.now };
        db.with_tx(|_| queue(&q, tip, "budget", t, "high", Map::new(), None))?;
    }
    Ok(skipped(SkipReason::Budget, target, detail, t0, vec![], text))
}

/// Where a sync's warnings go.
struct Queue<'a> {
    db: &'a SqliteStore,
    txn: &'a TxnRow,
    session: Option<&'a str>,
    target: &'a str,
    now: i64,
}

/// Queue advice for the agent; it replaces the held advice about the same landing (it says the same, and more).
#[allow(clippy::too_many_arguments)]
fn advise(q: &Queue, text: &str, severity: &str, what: &str, tip: &str, callers: &[AdaptItem], file: Option<&str>, held: &[i64]) -> StoreResult<()> {
    // One advice per tip while the sync waits: the dedupe key doesn't name the reason.
    let w = if what == "in_progress_op" || what == "budget" { "pending" } else { what };
    let mut extra = Map::new();
    caller_detail(callers, &mut extra);
    queue(q, tip, w, text, severity, extra, file)?;
    mark_superseded(q.db, held, q.now, "refresh_advice")
}

/// Commits a notification's advice is about: a landed warning's, a finding's, a pending sync's tip.
fn advice_commits(k: &str, d: Option<&str>) -> Vec<String> {
    let x: Value = d.and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null);
    if k.starts_with("landed:") {
        return x.get("commit").and_then(Value::as_str).map(|c| vec![c.to_string()]).unwrap_or_default();
    }
    if k.starts_with("check:") {
        return str_list(x.get("other").and_then(|o| o.get("commits")));
    }
    x.get("at").and_then(Value::as_str).map(|c| vec![c.to_string()]).unwrap_or_default()
}

fn has_all(cwd: &str, commits: &[String], head: &str) -> bool {
    !commits.is_empty() && commits.iter().all(|c| run(cwd, &["merge-base", "--is-ancestor", c, head]).code == 0)
}

/// Undelivered landed warnings of this work held for the sync, about commits `tip` has.
fn held_advice(db: &SqliteStore, txn_id: i64, tip: &str, cwd: &str) -> StoreResult<Vec<i64>> {
    let list = rows(
        db,
        "SELECT id, dedupe_key, detail_json FROM notification WHERE recipient_txn = ? AND delivered_at IS NULL
           AND dedupe_key LIKE 'landed:%' AND json_extract(detail_json, '$.hold') = 'refresh'",
        [txn_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
    )?;
    Ok(list.into_iter().filter(|(_, k, d)| has_all(cwd, &advice_commits(k, d.as_deref()), tip)).map(|r| r.0).collect())
}

/// Was the agent shown what this sync brings (a pending sync's advice, a landed warning), before it happened?
fn told_before(db: &SqliteStore, txn_id: i64, head: &str, cwd: &str) -> StoreResult<bool> {
    let list = rows(
        db,
        "SELECT dedupe_key, detail_json FROM notification WHERE recipient_txn = ? AND delivered_at IS NOT NULL
           AND json_extract(detail_json, '$.superseded') IS NULL AND (dedupe_key LIKE 'refresh:%:pending:%' OR dedupe_key LIKE 'landed:%') ORDER BY id DESC LIMIT 20",
        [txn_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
    )?;
    Ok(list.iter().any(|(k, d)| has_all(cwd, &advice_commits(k, d.as_deref()), head)))
}

/// Tell the work's agent that its workspace's git link is broken: once per way it is broken (a high warning of kind
/// `refresh`, `"refresh": "workspace_broken"`).
pub fn tell_broken(db: &SqliteStore, txn: &TxnRow, session: Option<&str>, b: &mascc_stig_check::workspaces::Broken, now: i64) -> StoreResult<()> {
    let Some(recipient) = recipient_of(db, txn, session)? else { return Ok(()) };
    db.enqueue_notification(&NewNotification {
        recipient_session: recipient,
        recipient_txn: Some(txn.id),
        source_session: None,
        source_txn: None,
        source_call: None,
        kind: "refresh".into(),
        severity: "high".into(),
        path: None,
        message: format!("{} Tell the user.", b.sentence),
        detail_json: Some(stringify(&json!({ "relevant": true, "refresh": "workspace_broken", "why": b.why, "code": mascc_stig_check::workspaces::Broken::CODE }))),
        dedupe_key: format!("refresh:{}:workspace_broken:{}", txn.id, b.why),
        coalesce_key: None,
        created_at: now,
    })?;
    Ok(())
}

/// Queue the sync's warning for the work's agent (inside the caller's store transaction).
fn queue(q: &Queue, at: &str, what: &str, text: &str, severity: &str, extra: Map<String, Value>, file: Option<&str>) -> StoreResult<()> {
    if let Some(n) = notice(q, at, what, text, severity, extra, file)? {
        q.db.enqueue_notification(&n)?;
    }
    Ok(())
}

/// The sync's warning [`queue`] queues (None: the work has no agent to tell).
fn notice(q: &Queue, at: &str, what: &str, text: &str, severity: &str, extra: Map<String, Value>, file: Option<&str>) -> StoreResult<Option<NewNotification>> {
    let Some(recipient) = recipient_of(q.db, q.txn, q.session)? else { return Ok(None) };
    let mut d = Map::new();
    d.insert("relevant".into(), json!(true));
    d.insert("refresh".into(), json!(what));
    d.insert("target".into(), json!(q.target));
    d.insert("at".into(), json!(at));
    for (k, v) in extra {
        d.insert(k, v);
    }
    Ok(Some(NewNotification {
        recipient_session: recipient,
        recipient_txn: Some(q.txn.id),
        source_session: None,
        source_txn: None,
        source_call: None,
        kind: "refresh".into(),
        severity: severity.into(),
        path: file.map(str::to_string),
        message: text.to_string(),
        detail_json: Some(stringify(&Value::Object(d))),
        dedupe_key: format!("refresh:{}:{what}:{at}", q.txn.id),
        coalesce_key: None,
        created_at: q.now,
    }))
}

/// The top-level session of the work (subagents fold into their parent): who reads the warning.
fn recipient_of(db: &SqliteStore, txn: &TxnRow, session: Option<&str>) -> StoreResult<Option<String>> {
    if let Some(s) = session {
        return Ok(Some(db.get_session(s)?.and_then(|r| r.parent_id).unwrap_or_else(|| s.to_string())));
    }
    db.one(
        "SELECT COALESCE(s.parent_id, c.session_id) FROM call c LEFT JOIN session s ON s.id = c.session_id
          WHERE c.txn_id = ? AND c.session_id IS NOT NULL ORDER BY c.id DESC LIMIT 1",
        [txn.id],
    )
}

/// Undelivered advice the sync answered: to bring the target in (a landed warning), or to rebase onto it (a finding
/// about commits the new HEAD has).
fn superseded(db: &SqliteStore, txn_id: i64, head: &str, cwd: &str) -> StoreResult<Vec<i64>> {
    let list = rows(
        db,
        "SELECT id, dedupe_key, detail_json FROM notification
          WHERE recipient_txn = ? AND delivered_at IS NULL AND (dedupe_key LIKE 'landed:%' OR dedupe_key LIKE 'check:%')",
        [txn_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
    )?;
    Ok(list.into_iter().filter(|(_, k, d)| has_all(cwd, &advice_commits(k, d.as_deref()), head)).map(|r| r.0).collect())
}

/// Undelivered advice of this work held for a sync: it announces that mascc will merge. (id, message, detail_json).
pub fn held_promises(db: &SqliteStore, txn_id: i64) -> StoreResult<Vec<(i64, String, Option<String>)>> {
    rows(
        db,
        "SELECT id, message, detail_json FROM notification WHERE recipient_txn = ? AND delivered_at IS NULL AND json_extract(detail_json, '$.hold') = 'refresh'",
        [txn_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
}

/// The target's tip in the coordinator's repository, for the workspace at `root` (a hook's own: its directory is read
/// to find its repository). File reads only.
fn coordinator_tip(root: &str, target: &str) -> Option<String> {
    let ctx = RepoContext::resolve(Path::new(root))?;
    read_ref(&ctx.repo, &format!("refs/heads/{target}"))
}

/// Advice that announced a sync, when the workspace's HEAD is the target's tip (the agent merged it itself): answered,
/// so it is not shown. File reads and SQL only. Returns how many.
pub fn answered_by_head(db: &SqliteStore, txn: &TxnRow, target: &str, now: i64) -> StoreResult<usize> {
    let held = held_promises(db, txn.id)?;
    if held.is_empty() {
        return Ok(0);
    }
    let Some(repo) = find_repo(txn.locator()) else { return Ok(0) };
    let Some(tip) = coordinator_tip(txn.locator(), target) else { return Ok(0) };
    if read_head(&repo).commit.as_deref() != Some(tip.as_str()) {
        return Ok(0);
    }
    mark_superseded(db, &held.iter().map(|h| h.0).collect::<Vec<_>>(), now, "merged")?;
    Ok(held.len())
}

/// The sync this step was to make did not happen (`why`): make what the agent is told true. SQL and file reads only:
/// runs inside the hook's store transaction. Returns how many notices it changed or queued.
pub fn explain_unkept(db: &SqliteStore, txn: &TxnRow, target: &str, why: &str, session: Option<&str>, now: i64, again: bool) -> StoreResult<usize> {
    let mut n = 0;
    let sentence = couldnt_sentence(target, why, again);
    let pend = pending_sentence(target);
    for (id, message, detail) in held_promises(db, txn.id)? {
        let mut d: Map<String, Value> = detail.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        d.shift_remove("hold");
        d.insert("unkept".into(), json!(why));
        // A landed warning announced the merge: it now says why there was none.
        let msg = if message.contains(&pend) { message.replacen(&pend, &sentence, 1) } else { message };
        db.conn().execute("UPDATE notification SET message = ?, detail_json = ? WHERE id = ?", params![msg, stringify(&Value::Object(d)), id])?;
        n += 1;
    }
    let tip = coordinator_tip(txn.locator(), target);
    if let Some(tip) = tip {
        let told = db.one::<i64>(
            "SELECT 1 FROM txn_event WHERE txn_id = ? AND kind = 'refresh_skip' AND json_extract(detail_json, '$.advised') = 1
               AND json_extract(detail_json, '$.tip') = ? AND id > COALESCE((SELECT MAX(id) FROM txn_event WHERE txn_id = ? AND kind = 'refresh'), 0) LIMIT 1",
            params![txn.id, tip, txn.id],
        )?;
        if told.is_some() {
            // Once per tip: the agent knows from then on that the merge is its own to run.
            let q = Queue { db, txn, session, target, now };
            let mut extra = Map::new();
            extra.insert("unkept".into(), json!(why));
            queue(&q, &tip, "unkept", &format!("{target} has the changes mascc said it would bring in at this step, but {sentence}"), "high", extra, None)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Before the hook decides anything (no git process, no policy): may a sync be due for the work in `cwd`'s workspace?
pub fn refresh_maybe_due(db: &SqliteStore, ctx: &RepoContext, cwd: &str, file: Option<&str>) -> bool {
    (|| -> StoreResult<bool> {
        let Some(repo) = find_repo(cwd) else { return Ok(false) };
        if repo.git_dir == repo.common_dir && ctx.in_clone.is_none() {
            return Ok(false);
        }
        let here = ctx.workspace_at(&repo.workspace_root);
        let Some(txn) = db.list_txns(Some("open"), Some(&here.id))?.into_iter().max_by_key(|t| t.id) else { return Ok(false) };
        let recorded = match db.get_workspace(&here.id)?.and_then(|w| w.target) {
            Some(t) => Some(t),
            None => db.get_meta("target")?,
        };
        let target = recorded.or_else(|| {
            if read_ref(&repo, "refs/heads/main").is_some() {
                Some("main".into())
            } else if read_ref(&repo, "refs/heads/master").is_some() {
                Some("master".into())
            } else {
                None
            }
        });
        if refresh_due(db, ctx, &txn, target.as_deref(), &here.locator)?.is_some() {
            return Ok(true);
        }
        let Some(last) = last_check(db, txn.id)? else { return Ok(false) };
        let changed = str_list(last.get("changed"));
        if last.get("reason").and_then(Value::as_str) != Some("not_relevant") || changed.is_empty() {
            return Ok(false);
        }
        let Some(file) = file else { return Ok(true) };
        let abs = mascc_stig_lang::extract::resolve(cwd, file);
        let rel = abs.strip_prefix(&format!("{}/", here.locator)).unwrap_or(&abs);
        Ok(changed.iter().any(|c| c == rel))
    })()
    .unwrap_or(false)
}

/// The path of a workspace's git dir, for callers that check an operation in progress.
pub fn git_dir_of(workspace_root: &str) -> Option<PathBuf> {
    find_repo(workspace_root).map(|r| r.git_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arity_and_args() {
        let a = arity("def h0(self, x, scale=1, *rest)").unwrap();
        assert_eq!((a.required, a.total, a.varargs), (1, 2, true));
        let a = arity("function f(a, b?)").unwrap();
        assert_eq!((a.required, a.total, a.varargs), (1, 2, false));
        assert_eq!(args_at("f(a, g(b, c), 'x,y')", 1).unwrap(), vec!["a", "g(b, c)", "'x,y'"]);
        assert_eq!(args_at("f()", 1).unwrap(), Vec::<String>::new());
        assert!(args_at("f(a", 1).is_none());
        assert_eq!(call_at("  y = h0 (1, 2)", "h0"), Some(9));
        assert_eq!(call_at("xh0(1)", "h0"), None);
    }

    #[test]
    fn a_deferred_sync_record_reads_back_as_it_was_kept() {
        let d = tempfile::tempdir().unwrap();
        let notice = NewNotification {
            recipient_session: "s".into(),
            recipient_txn: Some(3),
            kind: "refresh".into(),
            severity: "high".into(),
            path: Some("a.py".into()),
            message: "mascc merged main into this workspace.".into(),
            detail_json: Some("{\"refresh\":\"refreshed\"}".into()),
            dedupe_key: "refresh:3:refreshed:abc".into(),
            created_at: 5,
            ..Default::default()
        };
        let r = SyncRecord { txn_id: 3, ts: 7, detail: json!({"to": "abc"}), answered: vec![1, 2], now: 5, notice: Some(notice.clone()), shown: None };
        r.defer(d.path(), 9, Some(11), 812).unwrap();
        let files: Vec<_> = std::fs::read_dir(d.path().join(DEFERRED_DIR)).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "no temporary file left: {files:?}");
        let back = SyncRecord::from_json(&serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap()).unwrap();
        assert_eq!((back.txn_id, back.ts, back.detail, back.answered, back.now, back.shown), (3, 7, json!({"to": "abc"}), vec![1, 2], 5, Some((9, Some(11), 812))));
        assert_eq!(back.notice, Some(notice));
    }

    #[test]
    fn sentences() {
        assert_eq!(couldnt_sentence("main", "a merge is in progress", true), "mascc couldn't merge main into your workspace yet: a merge is in progress; it tries again at the next step, or run `git merge --autostash main`.");
        assert_eq!(couldnt_sentence("main", "x", false), "mascc couldn't merge main into your workspace: x; run `git merge --autostash main`.");
        assert_eq!(what_landed(&[], &[]), "new commits");
        assert_eq!(what_landed(&[], &["a.py".into()]), "new commits that change a.py");
        let l = LandedWork { txn_id: 1, agent: "t1".into(), files: vec!["a.py".into()] };
        assert_eq!(what_landed(&[l], &["a.py".into()]), "t1's change to a.py");
    }
}
