//! Work state (spec/cli.md `mascc state`, spec/grpc.md `State`): where one work stands against its
//! target, the same shape at both levels.
//!
//! | field | inner level (the store and the workspaces) | outer level (refs and branch summaries only) |
//! |---|---|---|
//! | `behind` | the target's commits the work's workspace lacks: how many, by whom, their landing sentences | the same, from the target's ref as last fetched |
//! | `ahead` | the work's commits the target lacks, and its uncommitted files (when its kind can tell) | committed and published only |
//! | `fits` | a preview of merging the target in: clean, or the units that would not fit; nothing changes | the same on the published tip |
//! | `landing` | none, in progress (by whom), landed (commit, when, by whom), rejected (findings, the sentence), deferred | landed or not, from the target's history |
//! | `lander` | who lands this work under the policy in force | the branch's owner, by a merge into the target |
//! | `asOf` | the store's revision | the refs read, and when they were fetched |
//!
//! What a level cannot know is listed in `unknown` (`uncommitted`, and with it `fits.uncommitted`: `fits` is then of the
//! committed tip; `landingAttempts` at the outer level only, where a landing attempt could exist and is not
//! published), never guessed.
//!
//! **Events.** A state is recorded as a `txn_event` of kind [`STATE_EVENT`] (its detail: the state) when it differs
//! from the last one recorded for the work: after every landing for every open work ([`after_landing`]), when a
//! landing starts, and when `mascc serve`'s [`Watcher`] sees a work's commit, its observed writes or its target move.
//! The event stream reads these rows (spec/grpc.md "Events" `state`): resumable and replayable like every event. When
//! the target moves (a landing, or a move `mascc serve` sees), the other branches the store knows hear it too
//! ([`record_known_branches`]): a workspace's last work that landed or was dropped, and the branch of a workspace with
//! no work yet (a `lifecycle` row [`BRANCH_STATE_EVENT`], no work). At the outer level, `mascc branch fetch` records
//! the state of this machine's branches and of every summarised one the same way.
//!
//! **The target's moves** are `lifecycle` rows [`TARGET_MOVED_EVENT`] (the `target-moved` event: from, to, who, and a
//! landing's sentence), recorded once per move, a move reported late never as one back ([`record_inner_move`], [`record_outer_move`]), before
//! the states they cause; also when no work is open.
//!
//! **Fits** is a `git merge-tree` of the work's tip (its snapshot with uncommitted changes) and the target's tip, on no
//! ref, with no working tree: cheap enough to compute for every open work at every landing; cached by the two tips
//! ([`fits`]).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use mascc_stig_core::clock::now_ms;
use mascc_stig_core::workspace::{Content, Workspace};
use mascc_stig_core::{Policy, TxnRow};
use mascc_stig_git::git::{diff_hunks, git_maybe, is_ancestor, merge_base, run as git_run};
use mascc_stig_lang::{
    names,
    parse::{lang_for, parse_scope},
    symbols::{extract_symbols, symbols_touching},
};
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::Store;
use serde_json::{json, Map, Value};

use crate::{branches, workspaces, Db, RepoContext, Result};

/// The `txn_event` that records a work's state (its detail is the state).
pub const STATE_EVENT: &str = "state";
/// The `lifecycle` event that records the state of a branch no work is on (no session): at the outer level, after a
/// fetch; at the inner level, a branch of a workspace the store knows that has no work yet, when its target moved.
pub const BRANCH_STATE_EVENT: &str = "BranchState";
/// The `lifecycle` event that records a move of a target branch (no session): the `target-moved` event.
pub const TARGET_MOVED_EVENT: &str = "TargetMoved";
/// At most this many commits are listed in `behind` and `ahead` (the counts are whole).
pub const MAX_LISTED: usize = 20;
/// At most this many files are listed in `ahead` (the counts are whole).
pub const MAX_FILES: usize = 200;
/// The fields a subscriber or caller who may not see a work's attention does not get (signals.events: owners).
pub const PRIVATE_FIELDS: &[&str] = &["ahead", "fits"];

// ---------------------------------------------------------------- fits

/// The units of one file that would not fit: where both sides changed (lines of the merge base), and the symbols or
/// names (units of a text file: headings, keys) there.
fn units_of(cwd: &str, base: &str, ours: &str, theirs: &str, path: &str) -> Value {
    let a = diff_hunks(cwd, base, ours, path);
    let b = diff_hunks(cwd, base, theirs, path);
    // Regions of the base both sides changed (overlapping or adjacent, as git's merge counts them).
    let mut regions: Vec<(i64, i64)> = vec![];
    for x in &a {
        for y in &b {
            let (xa, xb) = span(x.old);
            let (ya, yb) = span(y.old);
            if xa <= yb + 1 && ya <= xb + 1 {
                regions.push((xa.min(ya).max(1), xb.max(yb).max(1)));
            }
        }
    }
    regions.sort();
    let mut merged: Vec<(i64, i64)> = vec![];
    for (s, e) in regions {
        match merged.last_mut() {
            Some(l) if s <= l.1 + 1 => l.1 = l.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let text = mascc_stig_git::git::blob_bytes(cwd, base, path).map(|b| String::from_utf8_lossy(&b).into_owned());
    let mut symbols: BTreeSet<String> = BTreeSet::new();
    let mut unit_names: BTreeSet<String> = BTreeSet::new();
    if let Some(text) = &text {
        match lang_for(path) {
            Some(lang) => {
                let syms = extract_symbols(text, lang);
                for (s, e) in &merged {
                    for t in symbols_touching(&syms, [*s as usize, *e as usize]) {
                        symbols.insert(t.symbol.qualname.clone());
                    }
                }
            }
            None => {
                let per_line = names::line_names(path, text);
                for (s, e) in &merged {
                    let (s, e) = ((*s as usize).saturating_sub(1), (*e as usize).min(per_line.len()));
                    let inside: Vec<&names::Name> = per_line.get(s..e.max(s)).into_iter().flatten().flatten().filter(|n| n.def).collect();
                    if !inside.is_empty() {
                        unit_names.extend(inside.into_iter().map(|n| n.text.clone()));
                    } else if let Some(n) = per_line[..s.min(per_line.len())].iter().rev().find_map(|l| l.iter().find(|n| n.def)) {
                        // The section or key the lines are in: the nearest definition above them.
                        unit_names.insert(n.text.clone());
                    }
                }
            }
        }
    }
    let mut o = Map::new();
    o.insert("path".into(), json!(path));
    o.insert("lines".into(), Value::Array(merged.iter().map(|(s, e)| json!([s, e])).collect()));
    if text.is_none() || merged.is_empty() {
        // Added on both sides, deleted on one, binary: the whole file.
        o.insert("whole".into(), json!(true));
    }
    if !symbols.is_empty() {
        o.insert("symbols".into(), json!(symbols));
    }
    if !unit_names.is_empty() {
        o.insert("names".into(), json!(unit_names));
    }
    Value::Object(o)
}

/// A hunk's old side as an inclusive range; a pure insertion before line p is (p-1, p) (it touches both neighbours).
fn span(r: (i64, i64)) -> (i64, i64) {
    if r.1 < r.0 {
        (r.1.max(1), r.0)
    } else {
        r
    }
}

type FitsCache = Mutex<HashMap<(String, String), Value>>;

fn fits_cache() -> &'static FitsCache {
    static C: OnceLock<FitsCache> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Would merging `target_tip` into `work_tip` be clean? Computed in `cwd` (the coordinator's repository, which has
/// both commits), changing nothing: `{clean, units, at: {work, target}}`. `trivial`: the caller knows one contains the
/// other (nothing behind, or nothing ahead): clean, with no git. Cached by the two commits (a work tip with uncommitted
/// changes is its snapshot, a commit of its files: the same files are the same commit). None: git could not answer.
pub fn fits(cwd: &str, work_tip: &str, target_tip: &str, trivial: bool) -> Option<Value> {
    let at = json!({ "work": work_tip, "target": target_tip });
    if trivial || work_tip == target_tip {
        return Some(json!({ "clean": true, "units": [], "at": at }));
    }
    let key = (work_tip.to_string(), target_tip.to_string());
    if let Some(v) = fits_cache().lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return Some(v.clone());
    }
    let r = git_run(cwd, &["merge-tree", "--write-tree", "--name-only", "--no-messages", target_tip, work_tip], &Default::default()).ok()?;
    let v = match r.code {
        0 => json!({ "clean": true, "units": [], "at": at }),
        1 => {
            let files: Vec<String> = r.out.split('\n').skip(1).filter(|s| !s.is_empty()).map(str::to_string).collect::<BTreeSet<_>>().into_iter().collect();
            let base = merge_base(cwd, target_tip, work_tip)?;
            let units: Vec<Value> = parse_scope(|| files.iter().map(|f| units_of(cwd, &base, target_tip, work_tip, f)).collect());
            json!({ "clean": false, "units": units, "at": at })
        }
        _ => return None,
    };
    let mut c = fits_cache().lock().unwrap_or_else(|p| p.into_inner());
    if c.len() >= 1024 {
        c.clear();
    }
    c.insert(key, v.clone());
    Some(v)
}

// ---------------------------------------------------------------- the parts both levels share

/// How many commits `head` has that `tip` lacks (ahead), and `tip` has that `head` lacks (behind): one git call.
fn sides(cwd: &str, head: &str, tip: &str) -> Option<(i64, i64)> {
    let out = git_maybe(cwd, &["rev-list", "--left-right", "--count", &format!("{head}...{tip}")])?;
    let mut p = out.split_whitespace().map(|x| x.parse::<i64>().ok());
    Some((p.next()??, p.next()??))
}

/// The commits of `tip` that `have` lacks, newest first, along the first parent (one per landing on a target), at most
/// [`MAX_LISTED`]: (commit, author, email, subject, committer time in ms), from one git call.
fn first_parent(cwd: &str, tip: &str, have: &str) -> Vec<(String, String, String, String, i64)> {
    git_maybe(cwd, &["log", "--first-parent", "-n", &MAX_LISTED.to_string(), "--format=%H%x00%an%x00%ae%x00%s%x00%ct", tip, &format!("^{have}")])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut p = l.split('\0');
            let c = p.next().filter(|c| !c.is_empty())?.to_string();
            let (a, e, s, t) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or("0"));
            Some((c, a.to_string(), e.to_string(), s.to_string(), t.trim().parse::<i64>().unwrap_or(0) * 1000))
        })
        .collect()
}

/// A commit: author, email, subject, committer time (ms).
fn commit_line(cwd: &str, c: &str) -> (String, String, String, i64) {
    let s = git_maybe(cwd, &["show", "-s", "--format=%an%x00%ae%x00%s%x00%ct", c]).unwrap_or_default();
    let mut p = s.split('\0');
    let (a, e, subj, t) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or("0"));
    (a.to_string(), e.to_string(), subj.to_string(), t.trim().parse::<i64>().unwrap_or(0) * 1000)
}

/// `behind`: the `n` commits of the target the work lacks. `landing_of(commit)`: the landing a commit is, when known
/// (its sentence and who).
fn behind(cwd: &str, head: &str, target_tip: &str, n: i64, landing_of: &dyn Fn(&str) -> Option<Value>) -> Value {
    let mut by: Vec<String> = vec![];
    let listed = if n == 0 { vec![] } else { first_parent(cwd, target_tip, head) };
    let commits: Vec<Value> = listed
        .into_iter()
        .map(|(c, author, email, subject, time)| {
            let landing = landing_of(&c);
            let who = landing.as_ref().and_then(|l| l.get("who").and_then(Value::as_str).map(str::to_string)).unwrap_or_else(|| author.clone());
            if !who.is_empty() && !by.contains(&who) {
                by.push(who);
            }
            json!({ "commit": c, "author": { "name": author, "email": email }, "subject": subject, "time": time, "landing": landing })
        })
        .collect();
    json!({ "count": n, "by": by, "commits": commits })
}

/// The committed part of `ahead`: the work's `n` commits the target lacks, and the files they change.
fn ahead_committed(cwd: &str, head: &str, target_tip: &str, n: i64) -> Value {
    let (files, listed): (Vec<String>, _) = if n == 0 {
        (vec![], vec![])
    } else {
        let files = git_maybe(cwd, &["-c", "core.quotePath=false", "diff", "--no-renames", "--name-only", &format!("{target_tip}...{head}")]).unwrap_or_default();
        (files.lines().filter(|l| !l.is_empty()).map(str::to_string).collect(), first_parent(cwd, head, target_tip))
    };
    let commits: Vec<Value> = listed.into_iter().map(|(c, author, email, subject, time)| json!({ "commit": c, "author": { "name": author, "email": email }, "subject": subject, "time": time })).collect();
    json!({ "count": n, "commits": commits, "fileCount": files.len(), "files": files.into_iter().take(MAX_FILES).collect::<Vec<_>>() })
}

/// The landing policy of `target` at its tip (its committed policy, with the local one on top), once per process and
/// tip: every work landing there shares it.
fn landing_policy_at(ctx: &RepoContext, locator: &str, target: &str, tip: Option<&str>) -> Option<Policy> {
    type Memo = Mutex<HashMap<(String, String), Policy>>;
    static M: OnceLock<Memo> = OnceLock::new();
    let key = (target.to_string(), tip.unwrap_or("").to_string());
    let m = M.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(p) = m.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        // The local policy may have changed since: only the committed part is shared.
        if crate::policy_watch::stamp(ctx) == *STAMP.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(|| crate::policy_watch::stamp(ctx)) {
            return Some(p.clone());
        }
    }
    let p = crate::check::landing_policy(ctx, locator, target).ok()?;
    *STAMP.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = Some(crate::policy_watch::stamp(ctx));
    let mut g = m.lock().unwrap_or_else(|p| p.into_inner());
    if g.len() > 64 {
        g.clear();
    }
    g.insert(key, p.clone());
    Some(p)
}

static STAMP: OnceLock<Mutex<Option<crate::policy_watch::Stamp>>> = OnceLock::new();

// ---------------------------------------------------------------- the inner level

/// Who a work is (as the event stream's `work`): its transaction, session and agent, owner, workspace, branch, task.
pub fn work_of(db: &Db, txn: &TxnRow) -> Result<Value> {
    let ws = &txn.workspace.id;
    let session: Option<String> = db
        .one::<String>("SELECT session_id FROM call WHERE txn_id = ? AND session_id IS NOT NULL ORDER BY id LIMIT 1", [txn.id])?
        .or(db.one::<Option<String>>("SELECT owner FROM workspace WHERE id = ?", [ws])?.flatten());
    let agent: Option<String> = match &session {
        Some(s) => db.one::<Option<String>>("SELECT COALESCE(label, agent_kind) FROM session WHERE id = ?", [s])?.flatten(),
        None => None,
    };
    let (name, locator): (Option<String>, Option<String>) =
        db.conn().query_row("SELECT name, locator FROM workspace WHERE id = ?", [ws], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or((None, None));
    let owner = db.workspace_user(ws)?.unwrap_or_else(mascc_stig_core::workspace::this_user);
    let label = name.or_else(|| locator.as_deref().and_then(|l| Path::new(l).file_name()).map(|n| n.to_string_lossy().into_owned()));
    Ok(json!({ "txn": txn.id, "session": session, "agent": agent, "owner": owner, "workspace": ws, "workspaceName": label, "branch": txn.branch, "task": txn.task_key }))
}

/// How a work is named in a sentence: its agent (its owner), else its branch, else `work #N`.
fn who_words(w: &Value) -> String {
    let s = |k: &str| w.get(k).and_then(Value::as_str).filter(|x| !x.is_empty());
    match (s("agent"), s("owner")) {
        (Some(a), Some(o)) => format!("{a} ({o})"),
        (Some(a), None) => a.to_string(),
        _ => s("branch").map(str::to_string).unwrap_or_else(|| format!("work #{}", w["txn"])),
    }
}

/// The landing mascc recorded as `commit` (its candidate): the work that landed, its sentence and who.
fn recorded_landing(db: &Db, commit: &str) -> Option<Value> {
    let txn: i64 = db
        .one::<i64>("SELECT txn_id FROM commit_rec WHERE candidate = ? AND result IN ('landed', 'partial') ORDER BY id DESC LIMIT 1", [commit])
        .ok()
        .flatten()?;
    let t = db.get_txn(txn).ok().flatten()?;
    let work = work_of(db, &t).ok()?;
    let sentence: Option<String> = db
        .one::<Option<String>>("SELECT json_extract(detail_json, '$.summary') FROM txn_event WHERE txn_id = ? AND kind = 'outcome' ORDER BY id DESC LIMIT 1", [txn])
        .ok()
        .flatten()
        .flatten();
    let who = who_words(&work);
    Some(json!({ "txn": txn, "work": work, "who": who, "sentence": sentence }))
}

/// `landing` at the inner level: from the work's landing events.
fn landing_inner(db: &Db, txn: &TxnRow) -> Result<Value> {
    let last = db.last_txn_event(txn.id, &[crate::land::LANDING_EVENT, crate::land::OUTCOME_EVENT, "commit"])?;
    let detail = |d: Option<&String>| -> Value { d.and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null) };
    if txn.status == "committed" {
        let c = db.last_txn_event(txn.id, &["commit"])?;
        let d = detail(c.as_ref().and_then(|c| c.detail_json.as_ref()));
        let by = d.get("via").and_then(Value::as_str).unwrap_or(crate::land::LANDED_BY_DEFAULT);
        return Ok(json!({ "status": "landed", "commit": d.get("landed").cloned().unwrap_or(Value::Null), "at": txn.ended_at, "by": by, "target": d.get("target") }));
    }
    if txn.status == "aborted" {
        return Ok(json!({ "status": "none", "aborted": true }));
    }
    let Some(e) = last else { return Ok(json!({ "status": "none" })) };
    let d = detail(e.detail_json.as_ref());
    Ok(match e.kind.as_str() {
        k if k == crate::land::LANDING_EVENT => {
            let auto = d.get("auto").and_then(Value::as_bool).unwrap_or(false);
            let by = d.get("by").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| if auto { "mascc's automatic landing".into() } else { crate::land::LANDED_BY_DEFAULT.into() });
            json!({ "status": "in-progress", "by": by, "since": e.ts, "target": d.get("target") })
        }
        k if k == crate::land::OUTCOME_EVENT => match d.get("result").and_then(Value::as_str) {
            Some("rejected") => json!({ "status": "rejected", "at": e.ts, "sentence": d.get("summary"), "findings": d.get("findings").cloned().unwrap_or(json!([])), "target": d.get("target") }),
            Some("deferred") => json!({ "status": "deferred", "at": e.ts, "sentence": d.get("summary"), "target": d.get("target") }),
            // Landed (partial: some of it) and the work goes on.
            Some(r) => json!({ "status": if r == "partial" { "partial" } else { "none" }, "at": e.ts, "sentence": d.get("summary"), "commit": d.get("candidate"), "target": d.get("target") }),
            None => json!({ "status": "none" }),
        },
        _ => json!({ "status": "none" }),
    })
}

/// `lander`: who lands this work under `policy` (the work owner's automation settings).
pub fn lander_of(policy: &Policy) -> Value {
    let a = &policy.automation;
    let fallback = a.lander; // agent | harness
    match a.landing {
        "manual" => json!({ "by": fallback, "when": "manual", "policy": "automation.lander" }),
        when => json!({ "by": "mascc", "when": when, "else": fallback, "policy": "automation.landing" }),
    }
}

/// The paths of a short status (`M a.py`, `?? b.py`, `R a -> b`).
fn status_paths(s: &str) -> Vec<String> {
    let mut out: Vec<String> = s
        .lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let p = &l[3..];
            p.rsplit(" -> ").next().unwrap_or(p).trim_matches('"').to_string()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `ahead.uncommitted` from the workspace's status: its files, or null and `uncommitted` in `unknown` when its kind
/// can't tell (or no workspace is known). Returns the files (None: unknown).
fn uncommitted_of(content: Option<&dyn Content>, ahead: &mut Value, unknown: &mut Vec<&str>) -> Option<Vec<String>> {
    match content.and_then(|c| c.status()) {
        Some(s) => {
            let files = status_paths(&s);
            ahead["uncommitted"] = json!({ "fileCount": files.len(), "files": files.iter().take(MAX_FILES).collect::<Vec<_>>() });
            Some(files)
        }
        None => {
            ahead["uncommitted"] = Value::Null;
            unknown.push("uncommitted");
            None
        }
    }
}

/// `fits` of a workspace at `head` (with its `uncommitted` files: None, unknown) against `target_tip`, `(ahead,
/// behind)` commits apart. Uncommitted changes can meet the target only in files the target changed since their
/// common base: when one is, the preview is of the workspace's snapshot (its files as a commit), else of `head`. When
/// the uncommitted files are unknown, the preview is of the committed tip and `unknown` says so (`fits.uncommitted`):
/// never "clean" for changes it could not see. `recorded(work tip)`: an answer recorded before for that tip. None
/// (and `fits` in `unknown`): git could not answer, or no snapshot could be made.
#[allow(clippy::too_many_arguments)]
fn fits_of(
    cwd: &str,
    content: Option<&dyn Content>,
    head: &str,
    target_tip: &str,
    (n_ahead, n_behind): (i64, i64),
    uncommitted: Option<&[String]>,
    recorded: &dyn Fn(&str) -> Option<Value>,
    unknown: &mut Vec<&str>,
) -> Value {
    if uncommitted.is_none() {
        unknown.push(FITS_UNCOMMITTED);
    }
    let meets = n_behind > 0 && uncommitted.is_some_and(|u| !u.is_empty()) && {
        let changed = git_maybe(cwd, &["-c", "core.quotePath=false", "diff", "--no-renames", "--name-only", &format!("{head}...{target_tip}")]).unwrap_or_default();
        let changed: BTreeSet<&str> = changed.lines().collect();
        uncommitted.unwrap_or_default().iter().any(|f| changed.contains(f.as_str()))
    };
    let tip = if meets { content.and_then(|c| c.snapshot()) } else { Some(head.to_string()) };
    // Nothing behind, or nothing of its own (committed, or uncommitted where the target changed): clean.
    let trivial = n_behind == 0 || (n_ahead == 0 && !meets);
    match tip.and_then(|w| recorded(&w).or_else(|| fits(cwd, &w, target_tip, trivial))) {
        Some(f) => f,
        None => {
            unknown.push("fits");
            Value::Null
        }
    }
}

/// In `unknown`: `fits` is of the committed tip only, the uncommitted changes could not be read.
pub const FITS_UNCOMMITTED: &str = "fits.uncommitted";

/// The state of one work (its transaction) against its target, from the store and its workspace.
pub fn of_work(db: &Db, ctx: &RepoContext, txn: &TxnRow) -> Result<Value> {
    let timing = std::env::var_os("MASCC_STATE_TIMING").is_some();
    let t0 = std::time::Instant::now();
    let lap = |what: &str| {
        if timing {
            eprintln!("mascc: state of #{}: {what} at {} ms", txn.id, t0.elapsed().as_millis());
        }
    };
    let cwd = ctx.cwd();
    let local = crate::check::policy_for(ctx, None).map_err(|e| crate::Error::Msg(e.to_string()))?;
    let routing = crate::check::policy_for(ctx, Some(txn.locator())).unwrap_or(local);
    let target = crate::autoland::target_of(db, ctx, &routing, &txn.workspace.id, txn.branch.as_deref())?;
    let mut unknown: Vec<&str> = vec![];
    let work = work_of(db, txn)?;
    let mut o = Map::new();
    o.insert("level".into(), json!("inner"));
    o.insert("work".into(), work);
    o.insert("status".into(), json!(txn.status));
    o.insert("target".into(), json!(target));
    lap("target");
    // The target as the coordinator's repository has it: a read, never the kind's `Target::tip`, which for a remote
    // target may push, fetch or move the coordinator's branch (a landing's business, not a question's).
    let target_tip = target.as_deref().and_then(|t| mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{t}")));
    let content = if workspaces::exists(&txn.workspace) { workspaces::content(&txn.workspace) } else { None };
    let head = content.as_ref().and_then(|c| c.head());
    o.insert("head".into(), json!(head));
    o.insert("targetTip".into(), json!(target_tip));
    lap("head");
    let rev = db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0);
    // Both commits, in the coordinator's repository (a clone's head is there once published).
    let counted = match (&head, &target_tip) {
        (Some(h), Some(t)) => sides(&cwd, h, t).map(|c| (h, t, c)),
        _ => None,
    };
    match counted {
        Some((h, t, (n_ahead, n_behind))) => {
            o.insert("behind".into(), behind(&cwd, h, t, n_behind, &|c| recorded_landing(db, c)));
            lap("behind");
            let mut ahead = ahead_committed(&cwd, h, t, n_ahead);
            lap("ahead");
            let content = content.as_deref();
            let uncommitted = uncommitted_of(content, &mut ahead, &mut unknown);
            o.insert("ahead".into(), ahead);
            lap("uncommitted");
            // The last state recorded for the same two tips has the answer (another process computed it).
            let recorded = |w: &str| -> Option<Value> {
                let f = last_recorded(db, txn.id).ok().flatten()?.get("fits").cloned()?;
                (f["at"]["work"].as_str() == Some(w) && f["at"]["target"].as_str() == Some(t.as_str())).then_some(f)
            };
            o.insert("fits".into(), fits_of(&cwd, content, h, t, (n_ahead, n_behind), uncommitted.as_deref(), &recorded, &mut unknown));
        }
        _ => {
            // Landed or dropped work (its workspace moved on), a workspace not reachable from here, or no target.
            for k in ["behind", "ahead", "fits"] {
                o.insert(k.into(), Value::Null);
                unknown.push(k);
            }
        }
    }
    lap("fits");
    o.insert("landing".into(), landing_inner(db, txn)?);
    let policy = match &target {
        Some(t) => landing_policy_at(ctx, txn.locator(), t, target_tip.as_deref()).unwrap_or(routing),
        None => routing,
    };
    let policy = mascc_stig_store::shared::for_work_owner(db, policy, Some(&txn.workspace.id), None);
    o.insert("lander".into(), lander_of(&policy));
    lap("lander");
    o.insert("asOf".into(), json!({ "revision": rev }));
    o.insert("unknown".into(), json!(unknown));
    Ok(Value::Object(o))
}

/// The workspaces the store knows that are still there: each with its name.
fn store_workspaces(db: &Db) -> Vec<(Workspace, Option<String>)> {
    let Ok(mut st) = db.conn().prepare_cached("SELECT id, repository, kind, machine, locator, name FROM workspace WHERE removed_at IS NULL ORDER BY id") else { return vec![] };
    let rows = st.query_map([], |r| Ok((Workspace { id: r.get(0)?, repository: r.get(1)?, kind: r.get(2)?, machine: r.get(3)?, locator: r.get(4)? }, r.get::<_, Option<String>>(5)?)));
    rows.map(|rows| rows.filter_map(|r| r.ok()).filter(|(w, _)| workspaces::exists(w)).collect()).unwrap_or_default()
}

/// The workspace that has `branch` checked out: one the store knows (any kind), else a worktree of this repository on
/// this machine (read through its kind). With its name.
fn workspace_on(db: Option<&Db>, ctx: &RepoContext, branch: &str) -> Option<(Workspace, Option<String>, Box<dyn Content>)> {
    let on = |ws: Workspace, name: Option<String>| workspaces::content(&ws).filter(|c| c.branch().as_deref() == Some(branch)).map(|c| (ws, name, c));
    if let Some(found) = db.map(store_workspaces).unwrap_or_default().into_iter().find_map(|(w, n)| on(w, n)) {
        return Some(found);
    }
    let kind = mascc_stig_git::kinds::local();
    ctx.workspaces.iter().map(|root| kind.at(&ctx.repo.common_dir.to_string_lossy(), mascc_stig_core::this_machine(), &root.to_string_lossy())).find_map(|w| on(w, None))
}

/// The state of a branch of this repository that no work of the store is on (its tip from its ref): what the inner
/// level can say from refs and the workspace that has it checked out (`ws`, else the one found: [`workspace_on`]): its
/// uncommitted files, and `fits` with them. With no workspace, the uncommitted changes are unknown, and so is what
/// they would do to `fits` (`fits.uncommitted`).
pub fn of_local_branch(db: Option<&Db>, ctx: &RepoContext, branch: &str, target: &str, ws: Option<(Workspace, Option<String>)>) -> Result<Value> {
    let cwd = ctx.cwd();
    let tip = branches::resolve_branch(Path::new(&cwd), branch, "origin").ok_or_else(|| crate::Error::Msg(format!("no branch {branch}")))?;
    let target_tip = mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{target}")).ok_or_else(|| crate::Error::Msg(format!("no target branch {target}")))?;
    let landing_of = |c: &str| db.and_then(|db| recorded_landing(db, c));
    let (n_ahead, n_behind) = sides(&cwd, &tip, &target_tip).unwrap_or((0, 0));
    let mut ahead = ahead_committed(&cwd, &tip, &target_tip, n_ahead);
    let found = match ws {
        Some((w, n)) => workspaces::content(&w).map(|c| (w, n, c)),
        None => workspace_on(db, ctx, branch),
    };
    // Its files only when the workspace is at the branch's tip (a workspace on the branch is, unless it committed
    // since the ref was read).
    let content = found.as_ref().map(|(_, _, c)| c.as_ref()).filter(|c| c.head().as_deref() == Some(tip.as_str()));
    let mut unknown: Vec<&str> = vec![];
    let uncommitted = uncommitted_of(content, &mut ahead, &mut unknown);
    let fits = fits_of(&cwd, content, &tip, &target_tip, (n_ahead, n_behind), uncommitted.as_deref(), &|_| None, &mut unknown);
    // Commits of its own: a branch whose tip is on the target's first-parent history landed by a fast-forward only if
    // mascc recorded that landing.
    let own = db.is_some_and(|db| recorded_landing(db, &tip).is_some());
    let landing = landing_from_history(&cwd, &tip, &target_tip, own, &|c| landing_of(c).and_then(|r| r.get("who").cloned()).unwrap_or_else(|| json!(committer(&cwd, c))));
    let rev = match db {
        Some(db) => db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0),
        None => 0,
    };
    let policy = crate::check::landing_policy(ctx, &cwd, target).or_else(|_| crate::check::policy_for(ctx, None)).map_err(|e| crate::Error::Msg(e.to_string()))?;
    let mut work = json!({ "txn": null, "branch": branch });
    if let Some((w, name, _)) = &found {
        work["workspace"] = json!(w.id);
        work["workspaceName"] = json!(name.clone().unwrap_or_else(|| w.short_name()));
    }
    Ok(json!({
        "level": "inner",
        "work": work,
        "status": null,
        "target": target,
        "head": tip,
        "targetTip": target_tip,
        "behind": behind(&cwd, &tip, &target_tip, n_behind, &landing_of),
        "ahead": ahead,
        "fits": fits,
        "landing": landing,
        "lander": lander_of(&policy),
        "asOf": { "revision": rev, "refs": { format!("refs/heads/{branch}"): tip, format!("refs/heads/{target}"): target_tip } },
        // No work: no landing attempt (at the inner level a landing is a work's, and the store has none on it).
        "unknown": unknown,
    }))
}

// ---------------------------------------------------------------- the outer level

/// How `tip` came onto the target (when it is in the target's history): the commit of the target's first-parent
/// history that brought it in (a merge of it), and whether the target's first-parent history passes through `tip` itself
/// (a fast-forward, or a branch with no commits of its own). None: `tip` is not in the target.
fn landing_commit(cwd: &str, tip: &str, target_tip: &str) -> Option<(String, bool)> {
    if tip == target_tip {
        return Some((tip.to_string(), true));
    }
    if !is_ancestor(cwd, tip, target_tip) {
        return None;
    }
    let fp: Vec<String> = git_maybe(cwd, &["rev-list", "--first-parent", target_tip, &format!("^{tip}")]).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    let oldest = fp.last()?;
    if git_maybe(cwd, &["rev-parse", "--verify", "--quiet", &format!("{oldest}^1")]).as_deref() == Some(tip) {
        return Some((tip.to_string(), true));
    }
    let ap: BTreeSet<String> = git_maybe(cwd, &["rev-list", "--ancestry-path", &format!("{tip}..{target_tip}")]).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    fp.iter().rev().find(|c| ap.contains(*c)).map(|c| (c.clone(), false))
}

/// `landing` from the target's history: landed when the target brought `tip` in by a merge, or passes through it and
/// the branch had commits of its own (`own_commits`: false for a branch that only points into the target's history).
fn landing_from_history(cwd: &str, tip: &str, target_tip: &str, own_commits: bool, by: &dyn Fn(&str) -> Value) -> Value {
    match landing_commit(cwd, tip, target_tip) {
        Some((c, through)) if !through || own_commits => {
            let (_, _, _, time) = commit_line(cwd, &c);
            json!({ "status": "landed", "commit": c, "at": time, "by": by(&c) })
        }
        _ => json!({ "status": "none" }),
    }
}

fn committer(cwd: &str, c: &str) -> String {
    git_maybe(cwd, &["show", "-s", "--format=%cn", c]).unwrap_or_default()
}

/// When this repository last fetched (its FETCH_HEAD's time), in ms.
fn fetched_at(cwd: &str) -> Option<i64> {
    let p = git_maybe(cwd, &["rev-parse", "--path-format=absolute", "--git-path", "FETCH_HEAD"])?;
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(m.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// The landing a commit of the target is at the outer level: a merge of a branch a published summary describes (its
/// tip is the commit, or one of its parents): `{branch, who, sentence}`.
fn outer_landing_of(cwd: &str, summaries: &[(String, Value)], target: &str, c: &str) -> Option<Value> {
    let parents = git_maybe(cwd, &["rev-list", "--parents", "-n", "1", c]).unwrap_or_default();
    let ps: Vec<&str> = parents.split_whitespace().skip(1).collect();
    let (b, s) = std::iter::once(c).chain(ps.iter().copied()).find_map(|x| summaries.iter().find(|(_, s)| s["tip"].as_str() == Some(x)))?;
    let name = s["author"]["name"].as_str().unwrap_or("");
    let who = if name.is_empty() { b.clone() } else { format!("{b} ({name})") };
    Some(json!({ "branch": b, "who": who, "sentence": format!("{b} landed in {target}.") }))
}

/// The outer-level state of `branch` against `target` (the shared target, as last fetched from `remote`): from refs and
/// the branch summaries this repository has (published and fetched), with no store. `uncommitted` work and landing
/// attempts (in progress, rejected) are not published: `unknown`.
pub fn of_branch(cwd: &str, branch: &str, target: &str, remote: &str) -> Result<Value> {
    let p = Path::new(cwd);
    let (target_ref, target_tip) = branches::resolve_target(p, target, remote).ok_or_else(|| crate::Error::Msg(format!("no target {target} (fetch it from {remote})")))?;
    let summaries = branches::known_summaries(p);
    let summary = summaries.iter().find(|(b, _)| b == branch).map(|(_, s)| s.clone());
    let summary_ref = [branches::obs_ref(branch), format!("{}{branch}", branches::fetched_prefix(remote))].into_iter().find(|r| mascc_stig_git::git::rev_parse(cwd, r).is_some());
    // The branch's tip: this machine's own branch when it has one (its committed work is known here), else what is
    // published: the remote's branch, else the tip its summary describes. `published`: the remote has that tip.
    let remote_ref = format!("refs/remotes/{remote}/{branch}");
    let remote_tip = mascc_stig_git::git::rev_parse(cwd, &remote_ref);
    let local_ref = format!("refs/heads/{branch}");
    let (tip_ref, tip) = if let Some(t) = mascc_stig_git::git::rev_parse(cwd, &local_ref) {
        (local_ref, t)
    } else if let Some(t) = remote_tip.clone() {
        (remote_ref.clone(), t)
    } else if let Some(t) = summary.as_ref().and_then(|s| s["tip"].as_str()).filter(|t| mascc_stig_git::git::has_object(cwd, t)) {
        (summary_ref.clone().unwrap_or_default(), t.to_string())
    } else {
        return Err(crate::Error::Msg(format!("{NOT_FOUND}: no branch {branch} here or on {remote}, and no summary of it")));
    };
    let published = remote_tip.as_deref() == Some(tip.as_str()) || summary.as_ref().is_some_and(|s| s["tip"].as_str() == Some(tip.as_str()));
    let landing_of = |c: &str| outer_landing_of(cwd, &summaries, target, c);
    let (n_ahead, n_behind) = sides(cwd, &tip, &target_tip).unwrap_or((0, 0));
    let mut ahead = ahead_committed(cwd, &tip, &target_tip, n_ahead);
    ahead["uncommitted"] = Value::Null;
    let own = summary.as_ref().is_some_and(|s| s["commits"].as_array().is_some_and(|c| !c.is_empty()));
    let landing = landing_from_history(cwd, &tip, &target_tip, own, &|c| json!(committer(cwd, c)));
    let author = summary.as_ref().map(|s| s["author"].clone()).unwrap_or_else(|| {
        let (a, e, _, _) = commit_line(cwd, &tip);
        json!({ "name": a, "email": e })
    });
    let mut refs = Map::new();
    refs.insert(target_ref.clone(), json!(target_tip));
    if !tip_ref.is_empty() {
        refs.insert(tip_ref.clone(), json!(tip));
    }
    if let (Some(t), false) = (&remote_tip, tip_ref == remote_ref) {
        refs.insert(remote_ref.clone(), json!(t));
    }
    if let Some(r) = &summary_ref {
        refs.insert(r.clone(), json!(mascc_stig_git::git::rev_parse(cwd, r)));
    }
    Ok(json!({
        "level": "outer",
        "work": { "branch": branch, "author": author, "published": published, "summary": summary_ref },
        "status": null,
        "target": target,
        "head": tip,
        "targetTip": target_tip,
        "behind": behind(cwd, &tip, &target_tip, n_behind, &landing_of),
        "ahead": ahead,
        "fits": fits(cwd, &tip, &target_tip, n_ahead == 0 || n_behind == 0),
        "landing": landing,
        // The outer landing is a merge of the branch into the target (a pull request in practice),
        // by the branch's owner; `mascc branch check` is its landing check.
        "lander": { "by": "owner", "who": author, "how": format!("a merge into {target} (a pull request), checked by mascc branch check") },
        "asOf": { "refs": refs, "fetchedAt": fetched_at(cwd) },
        "unknown": ["uncommitted", FITS_UNCOMMITTED, "landingAttempts"],
    }))
}

/// The outer-level states of every branch this repository knows a summary of (published and fetched), and of
/// `also` (this machine's own branch), against `target`.
pub fn of_branches(cwd: &str, target: &str, remote: &str, also: Option<&str>) -> Vec<Value> {
    let mut names: Vec<String> = branches::known_summaries(Path::new(cwd)).into_iter().map(|(b, _)| b).filter(|b| b != target).collect();
    if let Some(b) = also.filter(|b| *b != target && !names.iter().any(|n| n == b)) {
        names.insert(0, b.to_string());
    }
    names.into_iter().filter_map(|b| of_branch(cwd, &b, target, remote).ok()).collect()
}

// ---------------------------------------------------------------- asking

/// What a caller asks for (`mascc state`, gRPC `State`, the SDKs' `state()`).
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// The work: its transaction id, its workspace (id or name), its branch or its task. None: the work of the
    /// workspace `dir` is in (else its branch).
    pub work: Option<String>,
    /// Every open work (inner level), or every branch with a summary (outer level).
    pub all: bool,
    /// `inner` or `outer`; None: inner when the store has the work, else outer.
    pub level: Option<String>,
    /// Who asks (signals.events): what they may see of others' open work.
    pub reader: String,
    /// The directory the caller is in (its workspace, its branch).
    pub dir: Option<std::path::PathBuf>,
}

/// An answer that is the caller's mistake: no such work, no such level.
pub const NOT_FOUND: &str = "no work";

fn current_branch(dir: &Path) -> Option<String> {
    git_maybe(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).filter(|b| !b.is_empty())
}

/// The states `q` asks for. `db`: the store (None: mascc is not enabled here, the git-only mode: outer level only).
pub fn query(db: Option<&Db>, ctx: &RepoContext, q: &Query) -> Result<Vec<Value>> {
    let level = q.level.as_deref().filter(|l| !l.is_empty());
    if let Some(l) = level.filter(|l| !matches!(*l, "inner" | "outer")) {
        return Err(crate::Error::Msg(format!("the level is inner or outer, not '{l}'")));
    }
    let policy = crate::check::policy_for(ctx, None).unwrap_or_else(|_| mascc_stig_core::policy::default_policy());
    let cwd = ctx.cwd();
    let dir = q.dir.clone().unwrap_or_else(|| Path::new(&cwd).to_path_buf());
    let outer = |work: Option<&str>| -> Result<Vec<Value>> {
        let remote = policy.branches.remote.clone();
        let target = branches::outer_target(Path::new(&cwd), policy.branches.target.as_deref(), &remote).ok_or_else(|| crate::Error::Msg("no target branch (main or master; branches.target)".into()))?;
        if q.all {
            return Ok(of_branches(&cwd, &target, &remote, current_branch(&dir).as_deref()));
        }
        let b = work.map(str::to_string).or_else(|| current_branch(&dir)).ok_or_else(|| crate::Error::Msg(format!("{NOT_FOUND}: not on a branch; name one with --work")))?;
        Ok(vec![of_branch(&cwd, &b, &target, &remote)?])
    };
    let db = match db {
        Some(db) if level != Some("outer") => db,
        _ if level == Some("inner") => return Err(crate::Error::Msg("the inner level needs mascc enabled here (its store); the outer level needs only refs".into())),
        _ => return outer(q.work.as_deref()),
    };
    let reader = if q.reader.is_empty() { mascc_stig_core::workspace::this_user() } else { q.reader.clone() };
    let shown = |v: Value| for_reader(&policy, v, &reader);
    let open: Vec<TxnRow> = db.list_txns(Some("open"), None)?.into_iter().filter(|t| workspaces::exists(&t.workspace)).collect();
    if q.all {
        return of_works(db, ctx, &open).into_iter().map(|r| r.map(&shown)).collect();
    }
    let found: Vec<TxnRow> = match q.work.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => match w.trim_start_matches('#').parse::<i64>() {
            Ok(id) => db.get_txn(id)?.into_iter().collect(),
            Err(_) => {
                let named = |t: &TxnRow| -> bool {
                    let name = db.one::<Option<String>>("SELECT name FROM workspace WHERE id = ?", [&t.workspace.id]).ok().flatten().flatten();
                    t.workspace.id == w || name.as_deref() == Some(w) || t.branch.as_deref() == Some(w) || t.task_key.as_deref() == Some(w) || t.workspace.short_name() == w
                };
                let open_named: Vec<TxnRow> = open.iter().filter(|t| named(t)).cloned().collect();
                if open_named.is_empty() {
                    // No open work by that name: the last one (landed or dropped).
                    db.list_txns(None, None)?.into_iter().filter(|t| named(t)).max_by_key(|t| t.id).into_iter().collect()
                } else {
                    open_named
                }
            }
        },
        None => {
            // The work of the caller's workspace.
            let root = mascc_stig_git::find_repo(&dir).map(|r| r.workspace_root);
            let root = ctx.in_clone.clone().or(root).map(|r| std::fs::canonicalize(&r).unwrap_or(r));
            open.iter().filter(|t| root.as_ref().is_some_and(|r| std::fs::canonicalize(t.locator()).map(|l| &l == r).unwrap_or(false) || Path::new(t.locator()) == r)).cloned().collect()
        }
    };
    if found.len() > 1 {
        let ids: Vec<String> = found.iter().map(|t| format!("#{}", t.id)).collect();
        return Err(crate::Error::Msg(format!("{} works match ({}): name one by its transaction", found.len(), ids.join(", "))));
    }
    if let Some(t) = found.first() {
        return Ok(vec![shown(of_work(db, ctx, t)?)]);
    }
    // A workspace the store knows (its id or name) that has no work: the branch it has checked out, as asking by that
    // branch answers, with its own files.
    if let Some(w) = q.work.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        if let Some((ws, name)) = store_workspaces(db).into_iter().find(|(x, n)| x.id == w || n.as_deref() == Some(w) || x.short_name() == w) {
            let label = name.clone().unwrap_or_else(|| ws.short_name());
            let branch = workspaces::content(&ws).and_then(|c| c.branch()).ok_or_else(|| crate::Error::Msg(format!("{NOT_FOUND} in workspace {label}, and it is not on a branch (a detached HEAD)")))?;
            if level == Some("outer") {
                return outer(Some(&branch));
            }
            let target = crate::autoland::target_of(db, ctx, &policy, &ws.id, Some(&branch))?.ok_or_else(|| crate::Error::Msg(format!("no target branch for workspace {label}")))?;
            if target == branch {
                return Err(crate::Error::Msg(format!("{NOT_FOUND} in workspace {label}: it has the target {target} checked out")));
            }
            return Ok(vec![shown(of_local_branch(Some(db), ctx, &branch, &target, Some((ws, name)))?)]);
        }
    }
    // No work of the store: a branch, from refs.
    let branch = q.work.clone().or_else(|| current_branch(&dir));
    let target = mascc_stig_git::git::default_target(&cwd, policy.target.as_deref().or(db.get_meta("target").ok().flatten().as_deref()));
    match (branch, target) {
        (Some(b), _) if level == Some("outer") => outer(Some(&b)),
        (Some(b), Some(t)) if b != t && mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{b}")).is_some() => Ok(vec![of_local_branch(Some(db), ctx, &b, &t, None)?]),
        (Some(b), _) if level.is_none() && branches::known_summaries(Path::new(&cwd)).iter().any(|(x, _)| *x == b) => outer(Some(&b)),
        // The checkout of the target itself (the main checkout): no work is here; say which to name.
        (Some(b), Some(t)) if b == t && q.work.is_none() => {
            let open: Vec<String> = db
                .list_txns(Some("open"), None)?
                .into_iter()
                .map(|x| match &x.branch {
                    Some(br) => format!("{} (branch {br})", x.workspace.short_name()),
                    None => x.workspace.short_name(),
                })
                .collect();
            let which = if open.is_empty() { "no work is open".to_string() } else { format!("the open works: {}", open.join(", ")) };
            Err(crate::Error::Msg(format!("{NOT_FOUND} here: this checkout has the target {t} checked out. Run it in a work's workspace, or name one with --work <workspace, branch or task> ({which})")))
        }
        (b, _) => Err(crate::Error::Msg(format!("{NOT_FOUND}{}", b.map(|b| format!(" named '{b}' (a transaction, workspace, branch or task)")).unwrap_or_else(|| " in this workspace; name one with --work".into())))),
    }
}

// ---------------------------------------------------------------- privacy

/// May `reader` see the attention of the work this state is of (signals.events, as the event stream judges it)?
pub fn reader_sees(policy: &Policy, state: &Value, reader: &str) -> bool {
    if policy.signals.events != "owners" || policy.signals.observers.iter().any(|o| o == reader) {
        return true;
    }
    if state["level"] != "inner" || state["status"] != "open" {
        return true; // landed or dropped work, and the outer level (everyone who can fetch sees every ref)
    }
    state["work"]["owner"].as_str() == Some(reader)
}

/// The state as `reader` may see it: without what the work changes (`ahead`, `fits`) when its attention is private to
/// its owner; `private` names what was left out.
pub fn for_reader(policy: &Policy, mut state: Value, reader: &str) -> Value {
    if reader_sees(policy, &state, reader) {
        return state;
    }
    if let Some(o) = state.as_object_mut() {
        for k in PRIVATE_FIELDS {
            o.insert((*k).into(), Value::Null);
        }
        o.insert("private".into(), json!(PRIVATE_FIELDS));
    }
    state
}

// ---------------------------------------------------------------- recording (the `state` event)

/// What a change is judged on: the state without `asOf` (a newer revision with nothing else changed is no change).
fn comparable(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("asOf");
    }
    v
}

/// The last state recorded for `txn`.
pub fn last_recorded(db: &Db, txn: i64) -> Result<Option<Value>> {
    Ok(db.last_txn_event(txn, &[STATE_EVENT])?.and_then(|e| e.detail_json).and_then(|d| serde_json::from_str(&d).ok()))
}

/// Record `state` for `txn` if it differs from the last one recorded (or `first`: none was). Looked at first without
/// the write lock (most calls change nothing, and a store transaction takes a revision), then again in one store
/// transaction, so two processes don't record the same change twice. Returns whether it was recorded.
pub fn record_if_changed(db: &Db, txn: i64, state: &Value, first: bool) -> Result<bool> {
    if !db.conn().is_autocommit() {
        return Ok(false); // inside a caller's store transaction: never hold it for this
    }
    let changed = |db: &Db| -> Result<bool> {
        Ok(match last_recorded(db, txn)? {
            Some(l) => comparable(&l) != comparable(state),
            None => first,
        })
    };
    if !changed(db)? {
        return Ok(false);
    }
    const UNCHANGED: &str = "the state was recorded meanwhile";
    let r = crate::land::in_tx(db, |db| {
        if !changed(db)? {
            return Err(crate::Error::Msg(UNCHANGED.into())); // rolls back: no revision taken
        }
        let mut s = state.clone();
        // Its revision: the one this store transaction took.
        s["asOf"]["revision"] = json!(db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0));
        db.insert_txn_event(txn, STATE_EVENT, now_ms(), Some(&s))?;
        Ok(true)
    });
    match r {
        Err(crate::Error::Msg(m)) if m == UNCHANGED => Ok(false),
        r => r,
    }
}

/// The states of `txns`, computed side by side (most of the time is git's, per work): at most [`THREADS`] at once,
/// each on a store connection of its own. In the order of `txns`.
pub fn of_works(db: &Db, ctx: &RepoContext, txns: &[TxnRow]) -> Vec<Result<Value>> {
    if txns.len() < 2 {
        return txns.iter().map(|t| of_work(db, ctx, t)).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: Mutex<Vec<Option<Result<Value>>>> = Mutex::new((0..txns.len()).map(|_| None).collect());
    std::thread::scope(|sc| {
        for _ in 0..THREADS.min(txns.len()) {
            sc.spawn(|| {
                let own = Db::open(&ctx.db_path, mascc_stig_store::StoreOptions::default());
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(t) = txns.get(i) else { break };
                    let r = match &own {
                        Ok(db) => of_work(db, ctx, t),
                        Err(e) => Err(crate::Error::Msg(e.to_string())),
                    };
                    out.lock().unwrap_or_else(|p| p.into_inner())[i] = Some(r);
                }
            });
        }
    });
    let _ = db;
    out.into_inner().unwrap_or_else(|p| p.into_inner()).into_iter().map(|r| r.unwrap_or_else(|| Err(crate::Error::Msg("not computed".into())))).collect()
}

/// How many works' states are computed at once.
pub const THREADS: usize = 4;

/// Compute and record the state of `txn` (when it changed; `first`: also when none was recorded).
pub fn record(db: &Db, ctx: &RepoContext, txn: &TxnRow, first: bool) -> Result<bool> {
    let s = of_work(db, ctx, txn)?;
    record_if_changed(db, txn.id, &s, first)
}

/// After a landing of `landed` (whatever its outcome): the state of every open work, and of the landed one, recorded
/// where it changed (`moved`: the landing moved the target, so every open work is behind it now: recorded also for a
/// work none was recorded for yet). Errors are logged, never the landing's. Synchronous: [`queue`] runs it off the
/// landing's path.
pub fn after_landing(db: &Db, ctx: &RepoContext, landed: i64, moved: bool) {
    let started = std::time::Instant::now();
    // The move first (`target-moved`: from the tip the landing validated to its commit, with its sentence), then where
    // every work stands now.
    let rec: Option<(String, Option<String>, Option<String>)> = if moved {
        db.conn()
            .query_row("SELECT target, target_tip, candidate FROM commit_rec WHERE txn_id = ? AND result IN ('landed', 'partial') ORDER BY id DESC LIMIT 1", [landed], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .ok()
            .flatten()
    } else {
        None
    };
    if let Some((target, from, Some(to))) = &rec {
        if let Err(e) = record_inner_move(db, &ctx.cwd(), target, from.as_deref(), to) {
            mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("the move of {target} by the landing of #{landed}: {e}"));
        }
    }
    let mut ids: Vec<i64> = db.list_txns(Some("open"), None).map(|v| v.into_iter().map(|t| t.id).collect()).unwrap_or_default();
    if !ids.contains(&landed) {
        ids.push(landed);
    }
    let n = ids.len();
    let txns: Vec<TxnRow> = ids.into_iter().filter_map(|id| db.get_txn(id).ok().flatten()).filter(|t| t.status != "open" || workspaces::exists(&t.workspace)).collect();
    for (t, s) in txns.iter().zip(of_works(db, ctx, &txns)) {
        if let Err(e) = s.and_then(|s| record_if_changed(db, t.id, &s, moved || t.id == landed)) {
            mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("work state of #{} after the landing of #{landed}: {e}", t.id));
        }
    }
    // And every other branch the store knows (landed works, workspaces with no work yet) on that target.
    let others = match &rec {
        Some((target, _, _)) => record_known_branches(db, ctx, target),
        None => 0,
    };
    if std::env::var_os("MASCC_STATE_TIMING").is_some() {
        eprintln!("mascc: work state of {n} works (and {others} other branches recorded) after a landing: {} ms", started.elapsed().as_millis());
    }
}

/// What the landing path asks to be recorded, off its path.
pub enum Job {
    /// A landing of this work started: its state (in progress, if it still is when the job runs).
    Started(i64),
    /// A landing of this work ended ([`after_landing`]; `moved`: it moved the target).
    Landed(i64, bool),
}

struct Worker {
    tx: std::sync::mpsc::Sender<(RepoContext, Job)>,
    pending: std::sync::Arc<(Mutex<usize>, std::sync::Condvar)>,
}

fn worker() -> &'static Mutex<Option<Worker>> {
    static W: OnceLock<Mutex<Option<Worker>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(None))
}

/// Record states for `job` on this process's state thread, in the order asked, without holding up the landing that
/// asks: a landing answers its caller, then the states follow. Each job computes the state when it runs, so a job that
/// runs late records what is true then, never an older state after a newer one. The thread has its own store
/// connection. A process that exits calls [`settle`] first (the CLI does), or its last jobs are lost (the watcher of
/// `mascc serve` catches up what it can see).
pub fn queue(ctx: &RepoContext, job: Job) {
    let mut w = worker().lock().unwrap_or_else(|p| p.into_inner());
    if w.is_none() {
        let (tx, rx) = std::sync::mpsc::channel::<(RepoContext, Job)>();
        let pending = std::sync::Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let p = pending.clone();
        let spawned = std::thread::Builder::new().name("mascc-state".into()).spawn(move || {
            let mut conns: HashMap<std::path::PathBuf, Db> = HashMap::new();
            for (ctx, job) in rx {
                if !conns.contains_key(&ctx.db_path) {
                    if let Ok(db) = Db::open(&ctx.db_path, mascc_stig_store::StoreOptions::default()) {
                        conns.insert(ctx.db_path.clone(), db);
                    }
                }
                if let Some(db) = conns.get(&ctx.db_path) {
                    match job {
                        Job::Started(t) => {
                            if let Ok(Some(txn)) = db.get_txn(t) {
                                if let Err(e) = record(db, &ctx, &txn, true) {
                                    mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("work state of #{t} as its landing starts: {e}"));
                                }
                            }
                        }
                        Job::Landed(t, moved) => after_landing(db, &ctx, t, moved),
                    }
                }
                let (n, cv) = &*p;
                let mut n = n.lock().unwrap_or_else(|e| e.into_inner());
                *n = n.saturating_sub(1);
                cv.notify_all();
            }
        });
        if spawned.is_err() {
            return; // no thread: no states recorded for this landing (the watcher may catch up)
        }
        *w = Some(Worker { tx, pending });
    }
    let Some(wk) = w.as_ref() else { return };
    *wk.pending.0.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    if wk.tx.send((ctx.clone(), job)).is_err() {
        *wk.pending.0.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
    }
}

/// Wait until every state [`queue`]d in this process is recorded (at most `limit`).
pub fn settle(limit: std::time::Duration) {
    let Some(pending) = worker().lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|w| w.pending.clone()) else { return };
    let (n, cv) = &*pending;
    let until = std::time::Instant::now() + limit;
    let mut g = n.lock().unwrap_or_else(|p| p.into_inner());
    while *g > 0 {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return;
        }
        g = cv.wait_timeout(g, left).unwrap_or_else(|p| p.into_inner()).0;
    }
}

/// Watches the open works for changes no landing records (`mascc serve`, at each of its own ticks): a commit or a sync
/// in a workspace, observed writes, the target moved by something other than mascc. A work is computed again only
/// when its fingerprint moved (its head, its target's tip, its last observed write, its last event); a state is
/// recorded when it differs from the last one recorded (or, for a work none was recorded for yet, from the first one
/// this watcher computed).
///
/// It also watches the targets: a target whose tip moved and stayed there for two looks (or that mascc recorded as a
/// landing's commit) is a `target-moved` event (unless the landing recorded it already), followed by the state of every
/// branch the store knows on that target ([`record_known_branches`]). Its first look records nothing, unless the target
/// moved since the last move recorded (while no watcher ran).
#[derive(Default)]
pub struct Watcher {
    seen: HashMap<i64, (Vec<Option<String>>, Value)>,
    /// Each target as the last look saw it.
    tips: HashMap<String, TipSeen>,
}

/// A target's tip at the watcher's last look: `settled` once its move is recorded (or there was none to record);
/// `before`, the settled tip before it.
#[derive(Clone)]
struct TipSeen {
    tip: String,
    settled: bool,
    before: Option<String>,
}

impl Watcher {
    /// The targets' moves (see above); returns how many rows were recorded.
    fn targets(&mut self, db: &Db, ctx: &RepoContext) -> Result<usize> {
        let cwd = ctx.cwd();
        let mut recorded = 0;
        for target in known_targets(db, ctx) {
            let Some(tip) = mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{target}")) else { continue };
            let last = last_move(db, "inner", &target)?.and_then(|l| l["to"].as_str().map(str::to_string));
            match self.tips.get(&target).cloned() {
                None => {
                    // The first look: a move to record only if the target moved since the last one recorded.
                    let settled = last.is_none() || last.as_deref() == Some(tip.as_str());
                    self.tips.insert(target.clone(), TipSeen { tip: tip.clone(), settled, before: last.clone() });
                    if settled {
                        continue;
                    }
                }
                Some(s) if s.tip == tip => {
                    if s.settled {
                        continue;
                    }
                    // It stayed there for a look: record it.
                }
                Some(s) => {
                    let before = if s.settled { Some(s.tip) } else { s.before };
                    self.tips.insert(target.clone(), TipSeen { tip: tip.clone(), settled: false, before });
                    // A landing mascc recorded at once; anything else once it stayed for a look (a landing of another
                    // process records its commit right after it moves the ref: by then it is known as one).
                    if recorded_landing(db, &tip).is_none() {
                        continue;
                    }
                }
            }
            let before = self.tips.get(&target).and_then(|s| s.before.clone());
            if record_inner_move(db, &cwd, &target, last.or(before).as_deref(), &tip)? {
                recorded += 1 + record_known_branches(db, ctx, &target);
            }
            if let Some(s) = self.tips.get_mut(&target) {
                s.settled = true;
            }
        }
        Ok(recorded)
    }

    /// One look at the targets and every open work; returns how many states (and moves) were recorded.
    pub fn tick(&mut self, db: &Db, ctx: &RepoContext) -> Result<usize> {
        let mut recorded = self.targets(db, ctx)?;
        let open = db.list_txns(Some("open"), None)?;
        let cwd = ctx.cwd();
        let local = crate::check::policy_for(ctx, None).map_err(|e| crate::Error::Msg(e.to_string()))?;
        let ids: BTreeSet<i64> = open.iter().map(|t| t.id).collect();
        self.seen.retain(|k, _| ids.contains(k));
        for t in open {
            if !workspaces::exists(&t.workspace) {
                continue;
            }
            let target = crate::autoland::target_of(db, ctx, &local, &t.workspace.id, t.branch.as_deref())?;
            let tip = target.as_deref().and_then(|n| mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{n}")));
            let head = workspaces::head(&t.workspace);
            // MAX over no rows is one NULL row: a work with no writes (or no events) yet has none, not an error.
            let write = db.one::<Option<i64>>("SELECT MAX(a.id) FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.mode = 'write'", [t.id])?.flatten();
            let event = db.one::<Option<i64>>("SELECT MAX(id) FROM txn_event WHERE txn_id = ? AND kind <> ?", params![t.id, STATE_EVENT])?.flatten();
            let print = vec![tip, head, write.map(|w| w.to_string()), event.map(|e| e.to_string())];
            if self.seen.get(&t.id).is_some_and(|(p, _)| *p == print) {
                continue;
            }
            let s = of_work(db, ctx, &t)?;
            let before = last_recorded(db, t.id)?.or_else(|| self.seen.get(&t.id).map(|(_, v)| v.clone()));
            if before.is_some_and(|b| comparable(&b) != comparable(&s)) && record_if_changed(db, t.id, &s, true)? {
                recorded += 1;
            }
            self.seen.insert(t.id, (print, s));
        }
        Ok(recorded)
    }
}

/// Record `state` (of a branch no work is on: [`of_local_branch`], [`of_branch`]) as a [`BRANCH_STATE_EVENT`]
/// lifecycle row if it differs from the last one recorded for that branch at that level (or none was).
pub fn record_branch_state(db: &Db, state: &Value) -> Result<bool> {
    let (Some(level), Some(branch)) = (state["level"].as_str(), state["work"]["branch"].as_str()) else { return Ok(false) };
    let last = |db: &Db| -> Result<Option<Value>> {
        Ok(db
            .one::<Option<String>>(
                "SELECT detail_json FROM lifecycle WHERE event = ? AND session_id IS NULL AND json_extract(detail_json, '$.work.branch') = ?
                   AND COALESCE(json_extract(detail_json, '$.level'), 'outer') = ? ORDER BY id DESC LIMIT 1",
                params![BRANCH_STATE_EVENT, branch, level],
            )?
            .flatten()
            .and_then(|d| serde_json::from_str(&d).ok()))
    };
    let changed = |db: &Db| -> Result<bool> { Ok(last(db)?.is_none_or(|l| comparable(&l) != comparable(state))) };
    if !db.conn().is_autocommit() || !changed(db)? {
        return Ok(false);
    }
    const UNCHANGED: &str = "the branch's state was recorded meanwhile";
    let r = crate::land::in_tx(db, |db| {
        if !changed(db)? {
            return Err(crate::Error::Msg(UNCHANGED.into()));
        }
        let mut s = state.clone();
        if level == "inner" {
            s["asOf"]["revision"] = json!(db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0));
        }
        db.insert_lifecycle(None, BRANCH_STATE_EVENT, now_ms(), Some(&s))?;
        Ok(true)
    });
    match r {
        Err(crate::Error::Msg(m)) if m == UNCHANGED => Ok(false),
        r => r,
    }
}

/// At the outer level, after a fetch: the state of each of `branches` (this machine's, and every branch a summary
/// describes), recorded as a [`BRANCH_STATE_EVENT`] lifecycle row where it changed since the last one recorded for
/// that branch.
pub fn record_branches(db: &Db, cwd: &str, target: &str, remote: &str, branches: &[String]) -> Result<usize> {
    let mut n = 0;
    for b in branches {
        let Ok(s) = of_branch(cwd, b, target, remote) else { continue };
        if record_branch_state(db, &s)? {
            n += 1;
        }
    }
    Ok(n)
}

// ---------------------------------------------------------------- the target moved (the `target-moved` event)

/// The last move of `target` recorded at `level`: its detail.
pub fn last_move(db: &Db, level: &str, target: &str) -> Result<Option<Value>> {
    Ok(db
        .one::<Option<String>>(
            "SELECT detail_json FROM lifecycle WHERE event = ? AND session_id IS NULL AND json_extract(detail_json, '$.target') = ?
               AND json_extract(detail_json, '$.level') = ? ORDER BY id DESC LIMIT 1",
            params![TARGET_MOVED_EVENT, target, level],
        )?
        .flatten()
        .and_then(|d| serde_json::from_str(&d).ok()))
}

/// What a move of a target from `from` to `to` was (the detail of a [`TARGET_MOVED_EVENT`]): `level`, `target`,
/// `from`, `to`, `commits` (the commits of `to`'s first-parent history that `from` lacks: 0 for a move back; null when
/// `from` is not known), `who`, `sentence` and `landing` when it was a landing (`landing`: the landing, as a commit of `behind`
/// names it), else `who` is the new tip's author and `sentence` and `landing` are null.
pub fn target_move(cwd: &str, level: &str, target: &str, from: Option<&str>, to: &str, landing: Option<Value>) -> Value {
    let commits = from.and_then(|f| git_maybe(cwd, &["rev-list", "--first-parent", "--count", to, &format!("^{f}")])).and_then(|n| n.trim().parse::<i64>().ok());
    let (who, sentence) = match &landing {
        Some(l) => (l["who"].clone(), l["sentence"].clone()),
        None => (json!(commit_line(cwd, to).0), Value::Null),
    };
    json!({ "level": level, "target": target, "from": from, "to": to, "commits": commits, "who": who, "sentence": sentence, "landing": landing })
}

/// Record `mv` ([`target_move`]) unless the last move recorded for its target and level already ends at its `to`.
pub fn record_move(db: &Db, mv: &Value) -> Result<bool> {
    let (Some(level), Some(target), Some(to)) = (mv["level"].as_str(), mv["target"].as_str(), mv["to"].as_str()) else { return Ok(false) };
    let known = |db: &Db| -> Result<bool> { Ok(last_move(db, level, target)?.is_some_and(|l| l["to"].as_str() == Some(to))) };
    if !db.conn().is_autocommit() || known(db)? {
        return Ok(false);
    }
    const KNOWN: &str = "the move was recorded meanwhile";
    let r = crate::land::in_tx(db, |db| {
        if known(db)? {
            return Err(crate::Error::Msg(KNOWN.into()));
        }
        db.insert_lifecycle(None, TARGET_MOVED_EVENT, now_ms(), Some(mv))?;
        Ok(true)
    });
    match r {
        Err(crate::Error::Msg(m)) if m == KNOWN => Ok(false),
        r => r,
    }
}

/// Is a move from `from` to `to` covered by the last recorded move (to `last`): the same tip, or, for a move that does
/// not start where the last one ended, a tip before it (a move reported late: a landing's job that runs after
/// `mascc serve`, or after a later landing, recorded it). A move that starts at `last` is never covered: the common
/// case (a landing from the tip the last move left) costs no git call.
fn covered(cwd: &str, last: Option<&str>, from: Option<&str>, to: &str) -> bool {
    last.is_some_and(|l| l == to || (Some(l) != from && is_ancestor(cwd, to, l)))
}

/// At the inner level, `target` is at `to` now (from `from`, when the caller knows: a landing's validated tip): record
/// the move, as a landing when mascc recorded one as `to`, unless it is [`covered`]. A move forward from the last
/// recorded tip to `from` that nothing recorded (a push while no `mascc serve` watched) is recorded first. Returns
/// whether anything was recorded.
pub fn record_inner_move(db: &Db, cwd: &str, target: &str, from: Option<&str>, to: &str) -> Result<bool> {
    let cwd = cwd.to_string();
    let last = last_move(db, "inner", target)?.and_then(|l| l["to"].as_str().map(str::to_string));
    if covered(&cwd, last.as_deref(), from, to) {
        return Ok(false);
    }
    let mut any = false;
    if let (Some(l), Some(f)) = (&last, from) {
        if l != f && f != to && is_ancestor(&cwd, l, f) {
            any |= record_move(db, &target_move(&cwd, "inner", target, Some(l), f, recorded_landing(db, f)))?;
        }
    }
    let from = from.map(str::to_string).or(last);
    if from.as_deref() == Some(to) {
        return Ok(any);
    }
    any |= record_move(db, &target_move(&cwd, "inner", target, from.as_deref(), to, recorded_landing(db, to)))?;
    Ok(any)
}

/// At the outer level, after a fetch: the shared target (as fetched from `remote`) moved from the last move recorded
/// (else from `before`, its tip before the fetch) to its tip now: record it, as the landing of a summarised branch when
/// it is a merge of one (`feature/alice (Alice)`, `feature/alice landed in main.`), else by the new tip's author.
pub fn record_outer_move(db: &Db, cwd: &str, target: &str, remote: &str, before: Option<&str>) -> Result<bool> {
    let Some((_, tip)) = branches::resolve_target(Path::new(cwd), target, remote) else { return Ok(false) };
    let last = last_move(db, "outer", target)?.and_then(|l| l["to"].as_str().map(str::to_string));
    let Some(from) = last.clone().or(before.map(str::to_string)) else { return Ok(false) };
    if covered(cwd, last.as_deref(), Some(&from), &tip) {
        return Ok(false);
    }
    if from == tip {
        return Ok(false);
    }
    let summaries = branches::known_summaries(Path::new(cwd));
    record_move(db, &target_move(cwd, "outer", target, Some(&from), &tip, outer_landing_of(cwd, &summaries, target, &tip)))
}

/// The targets the store's works and workspaces land on (the repository's configured one, and each recorded one).
fn known_targets(db: &Db, ctx: &RepoContext) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let policy = crate::check::policy_for(ctx, None).ok();
    let configured = policy.as_ref().and_then(|p| p.target.clone()).or_else(|| db.get_meta("target").ok().flatten());
    if let Some(t) = mascc_stig_git::git::default_target(ctx.cwd(), configured.as_deref()) {
        out.insert(t);
    }
    if let Ok(mut st) = db.conn().prepare_cached("SELECT DISTINCT target FROM workspace WHERE target IS NOT NULL AND removed_at IS NULL") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            out.extend(rows.filter_map(|r| r.ok()));
        }
    }
    out.into_iter().collect()
}

/// After `target` moved: the state of every branch the store knows that no open work is on (open works are recorded
/// by the caller): a workspace's last work (landed or dropped), else the branch the workspace has checked out (no
/// work yet), recorded where it changed or none was. Errors are logged.
pub fn record_known_branches(db: &Db, ctx: &RepoContext, target: &str) -> usize {
    let mut n = 0;
    let log = |e: &dyn std::fmt::Display| mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("work state of the branches after {target} moved: {e}"));
    let policy = match crate::check::policy_for(ctx, None) {
        Ok(p) => p,
        Err(e) => {
            log(&e);
            return 0;
        }
    };
    let mut done: Vec<TxnRow> = vec![];
    for (ws, name) in store_workspaces(db) {
        let txns = match db.list_txns(None, Some(&ws.id)) {
            Ok(t) => t,
            Err(e) => {
                log(&e);
                continue;
            }
        };
        if txns.iter().any(|t| t.status == "open") {
            continue;
        }
        if let Some(last) = txns.into_iter().max_by_key(|t| t.id) {
            done.push(last);
            continue;
        }
        let Some(branch) = workspaces::content(&ws).and_then(|c| c.branch()) else { continue };
        let t = match crate::autoland::target_of(db, ctx, &policy, &ws.id, Some(&branch)) {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            Err(e) => {
                log(&e);
                continue;
            }
        };
        if t != target || t == branch {
            continue;
        }
        match of_local_branch(Some(db), ctx, &branch, &t, Some((ws, name))).and_then(|s| record_branch_state(db, &s)) {
            Ok(true) => n += 1,
            Ok(false) => {}
            Err(e) => log(&e),
        }
    }
    for (t, s) in done.iter().zip(of_works(db, ctx, &done)) {
        if s.as_ref().is_ok_and(|s| s["target"].as_str() != Some(target)) {
            continue;
        }
        match s.and_then(|s| record_if_changed(db, t.id, &s, true)) {
            Ok(true) => n += 1,
            Ok(false) => {}
            Err(e) => log(&e),
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines_give_their_paths() {
        assert_eq!(status_paths(" M a.py\n?? new dir/b.md\nR  old.py -> new.py\n"), ["a.py", "new dir/b.md", "new.py"]);
        assert!(status_paths("").is_empty());
    }

    #[test]
    fn an_insertion_touches_both_neighbours() {
        assert_eq!(span((6, 5)), (5, 6));
        assert_eq!(span((3, 4)), (3, 4));
    }

    #[test]
    fn the_lander_follows_automation() {
        let mut p = mascc_stig_core::policy::default_policy();
        assert_eq!(lander_of(&p), json!({ "by": "mascc", "when": "on-done", "else": "agent", "policy": "automation.landing" }));
        p.automation.landing = "manual";
        p.automation.lander = "harness";
        assert_eq!(lander_of(&p), json!({ "by": "harness", "when": "manual", "policy": "automation.lander" }));
    }

    #[test]
    fn privacy_leaves_out_what_open_work_changes() {
        let mut p = mascc_stig_core::policy::default_policy();
        let s = json!({ "level": "inner", "status": "open", "work": { "owner": "bob" }, "ahead": { "count": 1 }, "fits": { "clean": true }, "behind": { "count": 2 } });
        assert_eq!(for_reader(&p, s.clone(), "alice"), s, "signals.events all: everyone sees it");
        p.signals.events = "owners";
        let hidden = for_reader(&p, s.clone(), "alice");
        assert_eq!((hidden["ahead"].clone(), hidden["fits"].clone(), hidden["behind"]["count"].clone()), (Value::Null, Value::Null, json!(2)));
        assert_eq!(hidden["private"], json!(["ahead", "fits"]));
        assert_eq!(for_reader(&p, s.clone(), "bob"), s, "its owner sees it");
        p.signals.observers = vec!["alice".into()];
        assert_eq!(for_reader(&p, s.clone(), "alice"), s, "an observer sees it");
    }

    /// Moves are recorded once, forward: a landing's move reported after a later one (or after `mascc serve` recorded
    /// it) is covered, never a move back; a move nothing recorded before a landing's comes first.
    #[test]
    fn target_moves_are_recorded_once_and_forward() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let g = |args: &[&str]| -> String {
            let o = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]).args(args).current_dir(&cwd).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        g(&["init", "-q", "-b", "main"]);
        let mut c = vec![];
        for i in 0..5 {
            g(&["commit", "-q", "--allow-empty", "-m", &format!("c{i}")]);
            c.push(g(&["rev-parse", "HEAD"]));
        }
        let db = Db::open(&dir.path().join("mascc.db"), mascc_stig_store::StoreOptions::default()).unwrap();
        let moves = || -> Vec<(String, String)> {
            let rows = db.conn().prepare("SELECT detail_json FROM lifecycle WHERE event = 'TargetMoved' ORDER BY id").unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap().map(|r| r.unwrap()).collect::<Vec<_>>();
            rows.iter().map(|d| serde_json::from_str::<Value>(d).unwrap()).map(|v| (v["from"].as_str().unwrap().to_string(), v["to"].as_str().unwrap().to_string())).collect()
        };
        assert!(record_inner_move(&db, &cwd, "main", Some(&c[0]), &c[1]).unwrap());
        // A later landing's job runs first, then the earlier one's: nothing more, nothing backward.
        assert!(record_inner_move(&db, &cwd, "main", Some(&c[1]), &c[2]).unwrap());
        assert!(!record_inner_move(&db, &cwd, "main", Some(&c[0]), &c[1]).unwrap());
        assert!(!record_inner_move(&db, &cwd, "main", Some(&c[1]), &c[2]).unwrap(), "recorded once");
        // A push nothing recorded (c2 → c3), then a landing from c3: both, in order.
        assert!(record_inner_move(&db, &cwd, "main", Some(&c[3]), &c[4]).unwrap());
        assert_eq!(moves(), [(c[0].clone(), c[1].clone()), (c[1].clone(), c[2].clone()), (c[2].clone(), c[3].clone()), (c[3].clone(), c[4].clone())]);
        let last = last_move(&db, "inner", "main").unwrap().unwrap();
        assert_eq!((last["commits"].as_i64(), last["sentence"].clone(), last["who"].as_str()), (Some(1), Value::Null, Some("t")), "{last:#}");
    }

    #[test]
    fn asof_is_not_a_change() {
        let a = json!({ "behind": { "count": 1 }, "asOf": { "revision": 3 } });
        let b = json!({ "behind": { "count": 1 }, "asOf": { "revision": 9 } });
        assert_eq!(comparable(&a), comparable(&b));
    }
}
