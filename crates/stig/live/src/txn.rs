//! The observe path of the SDK's transaction: record a call's accesses and queue the live
//! warnings they cause, take a delivery, record peeks, and the SDK's observe / sync / read / invalidations. The hook
//! (mascc-stig-hooks) uses `Work` for its tool events; mascc-stig-sdk builds the rest of the SDK on it.

use mascc_stig_core::Workspace;
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use mascc_stig_check::refresh::{refresh_blocked, refresh_mode, RefreshMode};
use mascc_stig_check::RepoContext;
use mascc_stig_core::agent::agent_label;
use mascc_stig_core::types::{AccessMode, CallEnd, CallPre, ResourceKey};
use mascc_stig_core::{AccessRecord, NotificationRow, Policy, TxnRow};
use mascc_stig_git::gitinfo::{find_repo, locate, read_head, real_path_loose};
use mascc_stig_git::target::{integration_target, TargetHints};
use mascc_stig_store::rusqlite::OptionalExtension;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

use crate::live::{generate_live_notices, root_of, take_notices, MyAccess, Notice, Who};
use crate::peek::{dependency_notices, format_peek, peek_at, peek_recorded_for, record_dependencies, record_peek, record_warning_peeks, written_texts, LookKind, PeekOptions, PeerWork, Reader, UncommittedRead};
use crate::refresh::{record_deferred, refresh_due, sync_work, RefreshOptions, RefreshTarget, SkipReason, SyncResult, REFRESH_BUDGET_MS};
use crate::envelope::Envelope;
use crate::signals::TakeOptions;
use crate::util::stringify;

/// Tool inputs are stored truncated to 4 KB per string (D8).
pub const MAX_INPUT_STRING: usize = 4096;
const MAX_MATCHES: usize = 500;

/// Where a workspace is now: its branch and HEAD (read on every event: the agent may commit or switch).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Where {
    /// The workspace (of the local kind: its locator is its directory on this machine).
    pub workspace: Option<Workspace>,
    pub branch: Option<String>,
    pub head: Option<String>,
}

impl Where {
    /// The workspace's directory.
    pub fn root(&self) -> Option<&str> {
        self.workspace.as_ref().map(|w| w.locator.as_str())
    }
}

/// Where the local workspace `ws` is now.
pub fn where_is(ctx_root: &Path, ctx_repo: &mascc_stig_git::gitinfo::RepoInfo, ws: &Workspace) -> Where {
    let root = ws.locator.as_str();
    let repo = if Path::new(root) == ctx_root { Some(ctx_repo.clone()) } else { find_repo(root) };
    let head = repo.map(|r| read_head(&r)).unwrap_or_default();
    Where { workspace: Some(ws.clone()), branch: head.branch, head: head.commit }
}

/// Give the workspaces that accesses touched a row (spec/store.md §7): an access of another workspace's copy names a
/// workspace that may have none yet. Those are the local kind's, among the repository's (`ctx`).
pub fn see_access_workspaces(db: &SqliteStore, ctx: &RepoContext, accesses: &[AccessRecord]) -> StoreResult<()> {
    let ids: std::collections::BTreeSet<&str> = accesses.iter().filter_map(|a| a.workspace_id.as_deref()).collect();
    if ids.is_empty() {
        return Ok(());
    }
    for root in &ctx.workspaces {
        let ws = ctx.workspace_at(root);
        if ids.contains(ws.id.as_str()) {
            db.see_workspace(&ws)?;
        }
    }
    Ok(())
}

/// A warning as the harness sees it (src/api.ts Warning).
#[derive(Debug, Clone, PartialEq)]
pub struct Warning {
    pub kind: String,
    pub severity: String,
    pub path: Option<String>,
    pub symbol: Option<String>,
    pub facet: Option<String>,
    pub from_agent: Option<String>,
    pub from_workspace: Option<String>,
    pub text: String,
    pub relevant: bool,
    pub created_at: i64,
    pub read: Option<Value>,
    pub as_of: Option<i64>,
    /// What a diff cannot tell; None for a warning about the agent's own work.
    pub envelope: Option<Envelope>,
    /// The hunks of the change that concern the agent (names), and how many more the change has.
    pub hunks: Vec<crate::names::ShownHunk>,
    pub more_hunks: usize,
    /// How it was delivered: `interrupt`, `digest` or `silent` (`signals.delivery`, `signals.tier`); empty when not
    /// known.
    pub delivery: String,
    /// Its tier class (`signals.tier`); empty when not known.
    pub tier: String,
    /// Its reader is an attached work's agent: no severity and no finding id in its line (crate::plain).
    pub plain: bool,
}

/// A hunk as text under a warning: a header line, then its lines indented. `plain` (an attached work's agent,
/// crate::plain): the header names its lines in words, `Their change to a.py, line 6:`, not `@@ -6,1 +6,1 @@`.
pub fn hunk_lines(hunks: &[crate::names::ShownHunk], more: usize, plain: bool) -> Vec<String> {
    let mut out = Vec::new();
    for h in hunks {
        match crate::plain::hunk_lines(&h.header).filter(|_| plain) {
            Some(at) => out.push(format!("  Their change to {}, {at}:", h.path)),
            None => out.push(format!("  Their change, {} {}:", h.path, h.header)),
        }
        out.extend(h.lines.iter().map(|l| format!("    {l}")));
    }
    if more > 0 {
        if let Some(h) = hunks.first() {
            out.push(format!("  {more} more {} in this change: `mascc diff --uncommitted {}`", if more == 1 { "hunk" } else { "hunks" }, h.path));
        }
    }
    out
}

impl Warning {
    /// The lines a warning adds to its text: its envelope (`head`, under the text's first line), then its hunks and
    /// what to do (`tail`, after the text).
    pub fn extra_lines(&self) -> (Vec<String>, Vec<String>) {
        let hunks = hunk_lines(&self.hunks, self.more_hunks, self.plain);
        let env = match &self.envelope {
            Some(e) => crate::envelope::text(e, &format!("{}\n{}", self.text, hunks.join("\n"))),
            None => vec![],
        };
        let (todo, head): (Vec<String>, Vec<String>) = env.into_iter().partition(|l| l.starts_with("  Do:"));
        let mut tail = hunks;
        tail.extend(todo);
        (head, tail)
    }

    /// The warning as the agent reads it (`- [high] …` and the lines under it; `- …` for an attached work's agent).
    pub fn notice(&self) -> Notice<'_> {
        let (head, tail) = self.extra_lines();
        if self.plain {
            return Notice { severity: "", message: &self.text, kind: None, head, extra: tail };
        }
        Notice { severity: &self.severity, message: &self.text, kind: Some(&self.kind), head, extra: tail }
    }

    /// A warning from its JSON ([`Warning::to_json`]).
    pub fn from_json(v: &Value) -> Option<Warning> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        Some(Warning {
            kind: s("kind")?,
            severity: s("severity")?,
            path: s("path"),
            symbol: s("symbol"),
            facet: s("facet"),
            from_agent: v.get("from").and_then(|f| f.get("agent")).and_then(Value::as_str).map(str::to_string),
            from_workspace: v.get("from").and_then(|f| f.get("workspace")).and_then(Value::as_str).map(str::to_string),
            text: s("text")?,
            relevant: v.get("relevant").and_then(Value::as_bool).unwrap_or(true),
            created_at: v.get("createdAt").and_then(Value::as_i64).unwrap_or(0),
            read: v.get("read").cloned(),
            as_of: v.get("asOf").and_then(Value::as_i64),
            envelope: v.get("envelope").and_then(Envelope::from_json),
            hunks: v.get("hunks").and_then(Value::as_array).map(|a| a.iter().filter_map(crate::names::ShownHunk::from_json).collect()).unwrap_or_default(),
            more_hunks: v.get("moreHunks").and_then(Value::as_u64).unwrap_or(0) as usize,
            delivery: s("delivery").unwrap_or_default(),
            tier: s("tier").unwrap_or_default(),
            plain: false,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("kind".into(), json!(self.kind));
        o.insert("severity".into(), json!(self.severity));
        o.insert("path".into(), json!(self.path));
        if let Some(s) = &self.symbol {
            o.insert("symbol".into(), json!(s));
        }
        if let Some(f) = &self.facet {
            o.insert("facet".into(), json!(f));
        }
        o.insert("from".into(), json!({ "agent": self.from_agent, "workspace": self.from_workspace }));
        o.insert("text".into(), json!(self.text));
        o.insert("relevant".into(), json!(self.relevant));
        o.insert("createdAt".into(), json!(self.created_at));
        if let Some(r) = &self.read {
            o.insert("read".into(), r.clone());
        }
        if let Some(a) = self.as_of {
            o.insert("asOf".into(), json!(a));
        }
        if let Some(e) = &self.envelope {
            o.insert("envelope".into(), e.to_json());
        }
        o.insert("hunks".into(), Value::Array(self.hunks.iter().map(crate::names::ShownHunk::to_json).collect()));
        o.insert("moreHunks".into(), json!(self.more_hunks));
        if !self.delivery.is_empty() {
            o.insert("delivery".into(), json!(self.delivery));
        }
        if !self.tier.is_empty() {
            o.insert("tier".into(), json!(self.tier));
        }
        Value::Object(o)
    }
}

/// One delivery: the warnings, and how many stay queued for the next one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Warnings {
    pub list: Vec<Warning>,
    pub more: usize,
    pub as_of: Option<i64>,
    /// A last line about warnings held because the session's interruptions reached their ceiling (`signals.budget`).
    pub held: Option<String>,
    /// The warnings as data for a host (spec/schemas/warning.json), one per warning of `list`, when the work was asked
    /// for them ([`Work::host_data`]); else empty.
    pub data: Vec<Value>,
}

impl Warnings {
    /// The block of text an agent gets (src/sdk.ts Mascc.format); empty when there are none.
    pub fn format(&self) -> String {
        if self.list.is_empty() && self.held.is_none() {
            return String::new();
        }
        let groups: Vec<Group> = consolidate(&self.list);
        let notices: Vec<Notice> = groups.iter().map(Group::notice).collect();
        crate::live::format_with(&notices, self.more, self.held.as_deref())
    }
}

/// One message of a delivery: a warning, or the warnings of one other work about one topic (tier class).
enum Group<'w> {
    One(&'w Warning),
    Many { severity: &'w str, kind: Option<&'w str>, message: String, head: Vec<String>, extra: Vec<String> },
}

impl Group<'_> {
    fn notice(&self) -> Notice<'_> {
        match self {
            Group::One(w) => w.notice(),
            Group::Many { severity, kind, message, head, extra } => Notice { severity, message, kind: *kind, head: head.clone(), extra: extra.clone() },
        }
    }
}

/// Who a warning is from, as its text names them (`bob (workspace wt-b, branch b)`), else its source agent; None for a
/// warning about the agent's own work.
fn who_of(w: &Warning) -> Option<String> {
    if w.from_agent.is_none() && w.from_workspace.is_none() {
        return None;
    }
    let first = w.text.split('\n').next().unwrap_or("");
    let rest = match &w.path {
        Some(p) => first.strip_prefix(&format!("{p}: ")).unwrap_or(first),
        None => first,
    };
    if let Some(i) = rest.find(" (workspace ") {
        if let Some(j) = rest[i..].find(')') {
            return Some(rest[..i + j + 1].to_string());
        }
    }
    w.from_agent.clone()
}

/// What a consolidated message says the works did, and what to do, per tier class.
fn topic(class: &str) -> (&'static str, &'static str) {
    match class {
        "ww" => ("changes to lines you are also changing", "agree with them who changes these lines (or wait for their work to land) before you edit them again"),
        "landed_over" => ("landed changes over lines you changed", "bring the target in (mascc merges it at your next step) and settle these places before you land"),
        "breaks" => ("changes that break code one of you calls", "adapt your side, or tell them"),
        "uses" => ("changes to names your code uses", "update your uses to their change before you go on"),
        "stale_read" => ("changes to lines you read", "re-read these places before you rely on them"),
        "duplicate" | "duplicate_same_file" => ("definitions or lines you both wrote", "agree with them who keeps which; one of you can use the other's"),
        _ => ("warnings", "look at each before you go on"),
    }
}

/// The directory all paths share (`billing/`), if any.
fn common_dir(paths: &[&str]) -> Option<String> {
    let first = paths.first()?;
    let mut dir: Vec<&str> = first.split('/').collect();
    dir.pop();
    for p in &paths[1..] {
        let parts: Vec<&str> = p.split('/').collect();
        let same = dir.iter().zip(&parts[..parts.len().saturating_sub(1)]).take_while(|(a, b)| a == b).count();
        dir.truncate(same);
    }
    (!dir.is_empty()).then(|| format!("{}/", dir.join("/")))
}

/// Who a group of warnings is from, and its tier class.
type GroupKey = (String, String);

/// The warnings of one delivery as messages: one per other work and topic (its tier class) when that work has several
/// warnings of it, else one per warning. A consolidated message names the work, how many places and where, a line per
/// warning, what to do, and where the detail is.
fn consolidate(list: &[Warning]) -> Vec<Group<'_>> {
    let mut keyed: Vec<(Option<GroupKey>, Vec<&Warning>)> = Vec::new();
    let off = mascc_stig_core::policy::tiers_off();
    // Stale reads of what the work only read, whoever changed the files: one message when there are several.
    let stale: Vec<&Warning> = if off { vec![] } else { list.iter().filter(|w| crate::live::groups_stale(&w.kind, &w.tier, &w.text)).collect() };
    let stale = if stale.len() >= crate::live::STALE_GROUP_MIN { stale } else { vec![] };
    let mut stale_placed = false;
    for w in list {
        if stale.iter().any(|s| std::ptr::eq(*s, w)) {
            if !std::mem::replace(&mut stale_placed, true) {
                keyed.push((Some((String::new(), STALE_GROUP.into())), stale.clone()));
            }
            continue;
        }
        let key = (!w.tier.is_empty() && !off).then(|| who_of(w).map(|who| (who, w.tier.clone()))).flatten();
        match keyed.iter_mut().find(|(k, _)| key.is_some() && *k == key) {
            Some((_, ws)) => ws.push(w),
            None => keyed.push((key, vec![w])),
        }
    }
    let mut out = Vec::new();
    for (key, ws) in keyed {
        let Some((who, class)) = key.filter(|_| ws.len() > 1) else {
            out.extend(ws.into_iter().map(Group::One));
            continue;
        };
        if class == STALE_GROUP {
            out.push(stale_group(&ws));
            continue;
        }
        let plain = ws.iter().any(|w| w.plain);
        let severity = if plain { "" } else { ws.iter().map(|w| w.severity.as_str()).max_by_key(|s| crate::live::sev_rank(s)).unwrap_or("low") };
        let kind = ws.iter().all(|w| w.kind == ws[0].kind && !plain).then_some(ws[0].kind.as_str());
        let paths: Vec<&str> = ws.iter().filter_map(|w| w.path.as_deref()).collect();
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for p in &paths {
            match counts.iter_mut().find(|(q, _)| q == p) {
                Some((_, c)) => *c += 1,
                None => counts.push((p, 1)),
            }
        }
        let dir = common_dir(&paths);
        let places: Vec<String> = counts
            .iter()
            .map(|(p, c)| {
                let p = dir.as_deref().and_then(|d| p.strip_prefix(d)).unwrap_or(p);
                if *c > 1 { format!("{p} ({c})") } else { p.to_string() }
            })
            .collect();
        let (what, todo) = topic(&class);
        let message = format!("{who}: {} {what}{}: {}.", ws.len(), dir.map(|d| format!(", in {d}")).unwrap_or_default(), places.join(", "));
        let head: Vec<String> = ws
            .iter()
            .map(|w| {
                let first = w.text.split('\n').next().unwrap_or("");
                let line = match &w.path {
                    Some(p) => first.replacen(&format!("{p}: {who} "), &format!("{p}: "), 1),
                    None => first.to_string(),
                };
                format!("  · {}", crate::live::clip(&line, 240))
            })
            .collect();
        let extra = vec![format!("  Do: {todo}. Details: `mascc check --live`.")];
        out.push(Group::Many { severity, kind, message, head, extra });
    }
    out
}

/// The group key's class of the stale reads grouped across works.
const STALE_GROUP: &str = "stale_read:all";
/// How many files a message of grouped stale reads names.
const STALE_GROUP_NAMED: usize = 3;

/// Several stale reads of what the work only read, as one message: how many files, the first few, who changed them,
/// and where each one is (spec/hooks.md "Warning delivery"):
/// `12 files you only read changed since you read them, in docs/: a.md, b.md, c.md and 9 more (bob (workspace wt-b, branch b)). None of them changed a signature or a name your code uses.`
fn stale_group<'w>(ws: &[&'w Warning]) -> Group<'w> {
    // An attached work's agent reads no severity and no finding id (crate::plain).
    let plain = ws.iter().any(|w| w.plain);
    let severity = if plain { "" } else { ws.iter().map(|w| w.severity.as_str()).max_by_key(|s| crate::live::sev_rank(s)).unwrap_or("low") };
    let mut paths: Vec<&str> = Vec::new();
    for p in ws.iter().filter_map(|w| w.path.as_deref()) {
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    let mut who: Vec<String> = Vec::new();
    for w in ws {
        if let Some(x) = who_of(w) {
            if !who.contains(&x) {
                who.push(x);
            }
        }
    }
    let dir = common_dir(&paths);
    let named: Vec<&str> = paths.iter().take(STALE_GROUP_NAMED).map(|p| dir.as_deref().and_then(|d| p.strip_prefix(d)).unwrap_or(p)).collect();
    let more = paths.len().saturating_sub(named.len());
    let files = if paths.len() == 1 { "1 file".to_string() } else { format!("{} files", paths.len()) };
    let by = match who.len() {
        0 => String::new(),
        1 => format!(" ({})", who[0]),
        n => format!(" ({} and {} other {})", who[0], n - 1, if n == 2 { "work" } else { "works" }),
    };
    let message = format!(
        "{files} you only read changed since you read them{}: {}{}{by}. None of them changed a signature or a name your code uses.",
        dir.map(|d| format!(", in {d}")).unwrap_or_default(),
        named.join(", "),
        if more > 0 { format!(" and {more} more") } else { String::new() },
    );
    let extra = vec!["  Do: read a file again before you rely on it. Details: `mascc check --live`.".to_string()];
    Group::Many { severity, kind: (!plain).then_some("stale_read"), message, head: vec![], extra }
}

/// An observation the SDK records (src/api.ts Observation).
#[derive(Debug, Clone, PartialEq)]
pub enum Observation {
    Read { path: String, lines: Option<(i64, i64)>, content: Option<String>, version_before: Option<String> },
    Write {
        path: String,
        /// Some(None): the write created the file.
        before: Option<Option<String>>,
        /// Some(None): the write deleted it; None: the file on disk now.
        after: Option<Option<String>>,
        lines: Option<(i64, i64)>,
        old_lines: Option<(i64, i64)>,
        version_before: Option<String>,
        version_after: Option<String>,
        tool: Option<(String, Value)>,
    },
    Search { pattern: String, matches: Vec<String>, path: Option<String>, glob: bool },
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// One session's work in one workspace (src/sdk.ts TransactionImpl).
pub struct Work<'a> {
    pub db: &'a SqliteStore,
    pub ctx: &'a RepoContext,
    /// Its workspace (of the local kind: its locator is the directory this process reads and records).
    pub workspace: Workspace,
    pub session: String,
    pub agent: Option<String>,
    pub task: Option<String>,
    /// The SDK's harness-given identity: it records its own session row (`touch`); the hook records its session itself.
    pub agent_kind: Option<String>,
    pub touch: bool,
    /// The call the last observation was recorded as: warnings delivered next are delivered "with" it.
    pub last_call: Cell<Option<i64>>,
    /// The next delivery is at a boundary (the agent committed or its tests passed): `digest` warnings come too.
    pub boundary: Cell<bool>,
    /// Deliveries also make the warnings as data for a host (`MASCC_ANSWER=full`: [`Warnings::data`]).
    pub host_data: Cell<bool>,
}

impl<'a> Work<'a> {
    /// The work of a hook call, whose session the hook records itself.
    pub fn attach(db: &'a SqliteStore, ctx: &'a RepoContext, workspace: &Workspace, session: &str, task: Option<&str>) -> Work<'a> {
        Work { db, ctx, workspace: workspace.clone(), session: session.into(), agent: None, task: task.map(str::to_string), agent_kind: None, touch: false, last_call: Cell::new(None), boundary: Cell::new(false), host_data: Cell::new(false) }
    }

    /// The SDK's begin(): a session of its own (`sdk:<locator>` hashed when none is given).
    pub fn begin(db: &'a SqliteStore, ctx: &'a RepoContext, workspace: &Workspace, session: Option<&str>, agent: Option<&str>, task: Option<&str>) -> Work<'a> {
        let session = session.map(str::to_string).unwrap_or_else(|| mascc_stig_core::home::sha1_hex(format!("sdk:{}", workspace.locator).as_bytes())[..16].to_string());
        Work {
            db,
            ctx,
            workspace: workspace.clone(),
            session,
            agent: agent.map(str::to_string),
            task: task.map(str::to_string),
            agent_kind: Some("sdk".into()),
            touch: true,
            last_call: Cell::new(None),
            boundary: Cell::new(false),
            host_data: Cell::new(false),
        }
    }

    /// The directory of this work's workspace (a `Work` reads and records files on this disk).
    pub fn root(&self) -> &str {
        &self.workspace.locator
    }

    pub fn where_now(&self) -> Where {
        where_is(&self.ctx.repo.workspace_root, &self.ctx.repo, &self.workspace)
    }

    /// The open transaction of this workspace's branch, opened on first use.
    pub fn txn_id(&self, w: &Where, now: i64) -> StoreResult<i64> {
        self.db.open_txn_for(&self.workspace, w.branch.as_deref(), w.head.as_deref(), now, self.task.as_deref())
    }

    /// The open work of this workspace (newest last).
    pub fn open(&self) -> StoreResult<Vec<TxnRow>> {
        self.db.list_txns(Some("open"), Some(&self.workspace.id))
    }

    /// Renew the lease of this workspace's open transaction, inside the caller's store transaction.
    pub fn renew(&self, ttl_ms: i64, now: i64) -> StoreResult<Option<(i64, &'static str)>> {
        let Some(txn) = self.open()?.pop() else { return Ok(None) };
        Ok(self.db.renew_lease(txn.id, now, ttl_ms)?.map(|r| (txn.id, r)))
    }

    /// Who this work is, for live warnings.
    pub fn who(&self, txn_id: Option<i64>, w: &Where) -> StoreResult<Who> {
        let label = match &self.agent {
            Some(a) => Some(a.clone()),
            None => match self.db.get_session(&self.session)? {
                Some(s) => match s.label {
                    Some(l) => Some(l),
                    None => match s.parent_id {
                        Some(p) => self.db.get_session(&p)?.and_then(|ps| ps.label),
                        None => None,
                    },
                },
                None => None,
            },
        };
        Ok(Who { session_id: self.session.clone(), root: root_of(self.db, &self.session)?, txn_id, workspace: Some(self.workspace.clone()), branch: w.branch.clone(), label })
    }

    /// Record a call's accesses and queue the live warnings they cause for other agents. Runs inside the caller's store
    /// transaction. Only reads and writes of this workspace's own files are compared with other work.
    pub fn record(&self, call_id: i64, accesses: &[AccessRecord], policy: Option<&Policy>, w: &Where, now: i64, texts: Vec<String>) -> StoreResult<()> {
        let db = self.db;
        let mut mine = Vec::new();
        // Files read inside another workspace (the other work's own copy): a real read of its version.
        let mut theirs: Vec<(String, String)> = Vec::new();
        see_access_workspaces(db, self.ctx, accesses)?;
        for a in accesses {
            let access_id = db.insert_access(call_id, a)?;
            let Some(r) = &a.resource else { continue };
            let mode = a.mode.as_str();
            if let (Some(ws), "read", "file", "repo") = (a.workspace_id.as_deref(), mode, r.kind.as_str(), r.scope.as_str()) {
                if ws != self.workspace.id && !theirs.iter().any(|(w, p)| w == ws && *p == r.path) {
                    theirs.push((ws.to_string(), r.path.clone()));
                }
            }
            if r.kind == "file" && r.scope == "repo" && (mode == "read" || mode == "write") && a.workspace_id.as_deref() == Some(self.workspace.id.as_str()) {
                let resource_id: i64 = db.one("SELECT resource_id FROM access WHERE id = ?", [access_id])?.unwrap_or(0);
                mine.push(MyAccess {
                    access_id,
                    resource_id,
                    path: r.path.clone(),
                    mode: mode.to_string(),
                    line_start: a.line_start,
                    line_end: a.line_end,
                    old_start: a.old_start,
                    old_end: a.old_end,
                    version_before: a.version_before.clone(),
                });
            }
        }
        let txn_id = db.call_txn(call_id)?;
        if let Some(p) = policy {
            generate_live_notices(db, p, &self.who(txn_id, w)?, call_id, &mine, now, texts, Some(self.ctx))?;
        }
        if let (Some(t), false) = (txn_id, theirs.is_empty()) {
            self.record_reads_of_theirs(t, call_id, &theirs, now)?;
        }
        // Code that uses a symbol the agent read of another work makes its work depend on the peer's.
        if let Some(t) = txn_id {
            if mine.iter().any(|a| a.mode == "write") {
                record_dependencies(db, t, &written_texts(db, call_id, self.root())?, now, Some(self.root()))?;
            }
        }
        Ok(())
    }

    /// Reads of files inside other open works' workspaces: each file the other work changed and has not landed is a
    /// read of its version (source 'read'), as the SDK's `read` is. Its unchanged files are nobody's unlanded changes.
    fn record_reads_of_theirs(&self, txn_id: i64, call_id: i64, theirs: &[(String, String)], now: i64) -> StoreResult<()> {
        let open = self.db.list_txns(Some("open"), None)?;
        for (ws, path) in theirs {
            let Some(t) = open.iter().find(|t| t.workspace.id == *ws && t.id != txn_id) else { continue };
            let work = PeerWork { txn_id: Some(t.id), workspace: t.workspace.clone(), branch: t.branch.clone(), who: crate::peek::work_name_of(self.db, t.id)? };
            let r = peek_at(Some(self.db), self.ctx, &self.workspace, path, &PeekOptions { git: false, cwd: Some(self.root()) }, Some(vec![work]))?;
            if r.kind != "path" || r.peers.is_empty() {
                continue;
            }
            record_peek(self.db, &Reader { txn_id, session_id: Some(self.session.clone()), workspace_root: self.root().to_string() }, &r, Some(call_id), now, LookKind::Read)?;
        }
        Ok(())
    }

    /// A `mascc diff --uncommitted` the hook saw in a shell call: record the look (a `peeked` event, no dependency),
    /// unless the command did.
    pub fn record_shell_peek(&self, call_id: i64, target: &str, cwd: &str, now: i64) -> StoreResult<()> {
        if peek_recorded_for(self.db, call_id)? {
            return Ok(());
        }
        let Some(txn_id) = self.db.call_txn(call_id)? else { return Ok(()) };
        let r = peek_at(Some(self.db), self.ctx, &self.workspace, target, &PeekOptions { git: false, cwd: Some(cwd) }, None)?;
        record_peek(self.db, &Reader { txn_id, session_id: Some(self.session.clone()), workspace_root: self.root().to_string() }, &r, Some(call_id), now, LookKind::Look)?;
        Ok(())
    }

    /// Take the warnings of one delivery, inside the caller's store transaction. `hold`: keep advice held for a sync.
    pub fn take(&self, policy: &Policy, call_id: Option<i64>, now: i64, hold: bool) -> StoreResult<Warnings> {
        let o = TakeOptions { boundary: self.boundary.get(), ..TakeOptions::default() };
        self.take_with(policy, call_id, now, hold, &o)
    }

    /// The delivery right after this step's sync, which looked at the queue when it began (`seen`: the newest
    /// notification then): advice held for a sync that was queued since waits for the next step
    /// ([`TakeOptions::held_after`]); `hold`: all of it waits (a merge the store did not record yet).
    pub fn take_after_sync(&self, policy: &Policy, call_id: Option<i64>, now: i64, seen: i64, hold: bool) -> StoreResult<Warnings> {
        let o = TakeOptions { boundary: self.boundary.get(), held_after: Some(seen), ..TakeOptions::default() };
        self.take_with(policy, call_id, now, hold, &o)
    }

    /// [`Work::take`] with the options of an SDK listener or a boundary (`signals`).
    pub fn take_with(&self, policy: &Policy, call_id: Option<i64>, now: i64, hold: bool, o: &TakeOptions) -> StoreResult<Warnings> {
        let db = self.db;
        // Work that builds on peeked code: is the peer changing it again, or has it dropped it?
        let txn = self.open()?.pop();
        if let (Some(t), true) = (&txn, policy.warn.enabled) {
            dependency_notices(db, Some(t.id), &[root_of(db, &self.session)?], now, policy.warn.uncommitted, Some(self.root()))?;
        }
        crate::privacy::suppress(db, self.ctx, &self.workspace.id, &root_of(db, &self.session)?, now)?;
        let o = &TakeOptions { call: call_id, ..o.clone() };
        let Some(sel) = take_notices(db, policy, &self.session, call_id, now, hold, o)? else { return Ok(Warnings::default()) };
        let (take, rest, levels, classes) = (sel.take, sel.rest, sel.levels, sel.classes);
        let held = self.held_line(policy, sel.over_budget)?;
        // Another user's work, as this workspace's user may see it (warn.other_users).
        let take = crate::privacy::screen(db, self.ctx, &self.workspace.id, take)?;
        // A delivered warning that shows a peer's code for a symbol counts as a peek of it (implicit peek).
        if let (Some(t), true) = (&txn, policy.warn.uncommitted) {
            record_warning_peeks(db, &Reader { txn_id: t.id, session_id: Some(self.session.clone()), workspace_root: self.root().to_string() }, &take, call_id, now)?;
        }
        let mut list = Vec::new();
        let mut data = Vec::new();
        let mut memo = crate::envelope::Memo::default();
        for ((n, level), class) in take.iter().zip(levels).zip(classes) {
            let mut w = to_warning(db, Some(self.ctx), n, &mut memo, now)?;
            w.delivery = level.to_string();
            w.tier = class.to_string();
            no_peek(&mut w, policy);
            if self.host_data.get() {
                data.push(crate::host::of_delivered(db, n, &w, class)?);
            }
            list.push(w);
        }
        let out = Warnings { list, more: rest, as_of: None, held, data };
        // What the agent pays for them is recorded with them.
        let text = out.format();
        let sizes: Vec<(i64, (i64, i64))> = take.iter().zip(&out.list).map(|(n, w)| (n.id, crate::signals::size(&crate::live::notice_line(&w.notice())))).collect();
        crate::signals::record_delivered(db, &sizes, (!text.is_empty()).then(|| crate::signals::size(&text)))?;
        Ok(out)
    }

    /// The line that says warnings are held by the session's ceiling on interruptions: once per change of their number.
    fn held_line(&self, policy: &Policy, n: usize) -> StoreResult<Option<String>> {
        let key = format!("signals:held:{}", root_of(self.db, &self.session)?);
        let before: usize = self.db.get_meta(&key)?.and_then(|v| v.parse().ok()).unwrap_or(0);
        if n == before {
            return Ok(None);
        }
        self.db.set_meta(&key, Some(&n.to_string()))?;
        // The ceiling its attach set counts the work's interruptions, across its sessions.
        let c = crate::signals::ceiling(self.db, policy, &root_of(self.db, &self.session)?)?;
        let (whose, source) = if c.work { ("this work's", "set for this work at its attach") } else { ("this session's", "`signals.budget`") };
        Ok((n > 0).then(|| {
            format!(
                "- {n} more {} held: {whose} interruptions reached their ceiling ({} an hour, {source}). They come at your next commit or passing test run. See them: `mascc status --warnings`.",
                if n == 1 { "warning" } else { "warnings" },
                c.per_hour
            )
        }))
    }

    /// The warnings one delivery would take now, not taken (a clone on another machine keeps them in its cache, shows
    /// them at its next event, and says so: [`Work::shown`]); and how many more wait. Work that builds on peeked code
    /// is looked at first, as [`Work::take`] does.
    pub fn pending(&self, policy: &Policy, now: i64) -> StoreResult<Option<(Vec<NotificationRow>, usize)>> {
        let db = self.db;
        if let (Some(t), true) = (self.open()?.pop(), policy.warn.enabled) {
            dependency_notices(db, Some(t.id), &[root_of(db, &self.session)?], now, policy.warn.uncommitted, Some(self.root()))?;
        }
        crate::privacy::suppress(db, self.ctx, &self.workspace.id, &root_of(db, &self.session)?, now)?;
        match crate::live::select_notices(db, policy, &self.session, now, false)? {
            Some((take, more)) => Ok(Some((crate::privacy::screen(db, self.ctx, &self.workspace.id, take)?, more))),
            None => Ok(None),
        }
    }

    /// The warnings `ids` were shown to the agent at the event whose call is `call_id` (its clone's hook showed them
    /// from its cache): those still pending for this session are delivered now, inside the caller's store transaction,
    /// as [`Work::take`] delivers (a warning that showed a peer's code counts as a peek of it).
    pub fn shown(&self, policy: &Policy, ids: &[i64], call_id: Option<i64>, now: i64) -> StoreResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let db = self.db;
        let root = root_of(db, &self.session)?;
        let rows: Vec<NotificationRow> = db.pending_notifications(&root, 10_000, false)?.into_iter().filter(|n| ids.contains(&n.id)).collect();
        if rows.is_empty() {
            return Ok(());
        }
        db.mark_delivered(&rows.iter().map(|n| n.id).collect::<Vec<_>>(), now, call_id)?;
        // What was shown of another user's work: no code with warn.other_users names, so no peek of it.
        let rows = crate::privacy::screen(db, self.ctx, &self.workspace.id, rows)?;
        if let (Some(t), true) = (self.open()?.pop(), policy.warn.uncommitted) {
            record_warning_peeks(db, &Reader { txn_id: t.id, session_id: Some(self.session.clone()), workspace_root: self.root().to_string() }, &rows, call_id, now)?;
        }
        Ok(())
    }

    /// The SDK's session row of harness-given identity: the agent's name is its label.
    fn touch_session(&self, w: &Where, now: i64) -> StoreResult<()> {
        use mascc_stig_store::rusqlite::types::Value as Sql;
        let existing = self.db.get_session(&self.session)?;
        let mut cols: Vec<(&str, Sql)> = Vec::new();
        if existing.is_none() {
            cols.push(("agent_kind", Sql::Text(self.agent_kind.clone().unwrap_or_else(|| "sdk".into()))));
            cols.push(("base_commit", w.head.clone().map(Sql::Text).unwrap_or(Sql::Null)));
            cols.push(("started_at", Sql::Integer(now)));
        }
        if let Some(a) = &self.agent {
            cols.push(("label", Sql::Text(a.clone())));
        }
        self.db.see_workspace(&self.workspace)?;
        cols.push(("workspace_id", Sql::Text(self.workspace.id.clone())));
        if let Some(b) = &w.branch {
            cols.push(("branch", Sql::Text(b.clone())));
        }
        cols.push(("last_seen_at", Sql::Integer(now)));
        self.db.upsert_session(&self.session, &cols)
    }

    /// The SDK's observe(): record an observation as a completed call, then (automation.sync auto) consider a sync.
    pub fn observe(&self, o: &Observation, policy: &Policy, now: i64) -> StoreResult<Option<SyncResult>> {
        self.observe_with(o, policy, now, |_, _, _, _| Ok(()))
    }

    /// Record an adapter's replication entry atomically with the locally derived accesses.
    pub fn observe_with(&self, o: &Observation, policy: &Policy, now: i64,
        append: impl FnOnce(&Where, i64, &str, &[AccessRecord]) -> StoreResult<()>) -> StoreResult<Option<SyncResult>> {
        let db = self.db;
        let w = self.where_now();
        let (accesses, texts, tool, input) = self.to_accesses(o);
        mascc_stig_store::lease::expire_leases(db, now)?;
        self.record_deferred();
        db.with_tx(|db| {
            if self.touch {
                self.touch_session(&w, now)?;
            }
            let txn_id = self.txn_id(&w, now)?;
            let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
            let call_id = db.insert_call_pre(&CallPre {
                call_key: format!("sdk:{}:{now}:{}:{seq}", self.session, std::process::id()),
                tool_use_id: None,
                session_id: Some(self.session.clone()),
                txn_id: Some(txn_id),
                tool_name: Some(tool.clone()),
                workspace_id: Some(self.workspace.id.clone()),
                branch: w.branch.clone(),
                head_commit: w.head.clone(),
                cwd: Some(self.root().to_string()),
                ts_pre: now,
                input_json: Some(stringify(&truncate_strings(&input, MAX_INPUT_STRING))),
                pre_state_json: None,
                prompt_id: None,
            })?;
            db.complete_call(call_id, &CallEnd { status: "ok".into(), ts_post: now, duration_ms: Some(0), error: None })?;
            self.record(call_id, &accesses, Some(policy), &w, now, texts.clone())?;
            self.renew(policy.lease_ttl_ms, now)?;
            append(&w, call_id, &tool, &accesses)?;
            self.last_call.set(Some(call_id));
            Ok(())
        })?;
        // automation.sync auto: an observation is a tool-call boundary, as the hook's PostToolUse is.
        if refresh_mode(policy) == RefreshMode::Auto {
            if let Some(due) = self.refresh_target(&w, RefreshMode::Auto, now)? {
                let deadline = mascc_stig_core::clock::wall_ms() + REFRESH_BUDGET_MS as i64;
                let opts = RefreshOptions { workspace: &self.workspace, session: Some(&self.session), call_id: self.last_call.get(), mode: RefreshMode::Auto, automatic: true, digest: policy.signals.sync_digest, now, deadline, elsewhere: None };
                return Ok(Some(self.sync_now(&due, &opts)?));
            }
        }
        Ok(None)
    }

    /// The integration branch of this workspace's work (src/sdk.ts conflictsTarget).
    pub fn target(&self, branch: Option<&str>) -> StoreResult<Option<String>> {
        let recorded = self.db.get_workspace(&self.workspace.id)?.and_then(|w| w.target);
        let setup = self.db.get_meta("target")?;
        Ok(integration_target(&self.ctx.repo, &TargetHints { recorded: recorded.as_deref(), setup: setup.as_deref(), branch, ..Default::default() }))
    }

    /// The target to consider bringing in, when the policy allows it and something new is there (no git process).
    fn refresh_target(&self, w: &Where, mode: RefreshMode, now: i64) -> StoreResult<Option<RefreshTarget>> {
        let Some(txn) = self.open()?.pop() else { return Ok(None) };
        let Some(target) = self.target(w.branch.as_deref())? else { return Ok(None) };
        if refresh_blocked(self.db, mode, &self.workspace, Some(&target), Some(&self.session), now).map_err(crate::util::other)?.is_some() {
            return Ok(None);
        }
        refresh_due(self.db, self.ctx, &txn, Some(&target), self.root())
    }

    /// The SDK's sync(): bring the target in now, if it is safe.
    pub fn sync(&self, policy: &Policy, now: i64) -> StoreResult<SyncResult> {
        let t0 = mascc_stig_core::clock::wall_ms();
        self.record_deferred();
        let w = self.where_now();
        let mode = refresh_mode(policy);
        let target = self.target(w.branch.as_deref())?;
        let skip = |reason: SkipReason, detail: String| SyncResult::Skipped { reason, target: target.clone(), files: vec![], detail, text: None, ms: mascc_stig_core::clock::wall_ms() - t0 };
        let Some(t) = target.clone() else { return Ok(skip(SkipReason::Failed, "no target branch found".into())) };
        // A git worktree no longer linked to the repository: its sentence, not a git step's failure.
        if let Some(b) = mascc_stig_check::workspaces::broken(self.ctx, &self.workspace, Some(&t)) {
            return Ok(skip(SkipReason::Failed, b.sentence));
        }
        // Asked for explicitly: advise only stops the automatic sync; off, and the kind of checkout, stop this one too.
        let m = if mode == RefreshMode::Off { RefreshMode::Off } else { RefreshMode::Auto };
        if let Some(b) = refresh_blocked(self.db, m, &self.workspace, Some(&t), Some(&self.session), now).map_err(crate::util::other)? {
            return Ok(skip(SkipReason::Policy, b));
        }
        // The target's tip as the coordinator has it, as the automatic sync reads it (`refresh_due_at`): a clone's own
        // branch of that name is only as new as its last fetch, and the sync fetches the tip when the clone lacks it.
        let Some(tip) = mascc_stig_git::gitinfo::read_ref(&self.ctx.repo, &format!("refs/heads/{t}")) else { return Ok(skip(SkipReason::Failed, format!("no branch {t}"))) };
        if Some(&tip) == w.head.as_ref() {
            return Ok(skip(SkipReason::NoChange, format!("the workspace already has {t}")));
        }
        mascc_stig_store::lease::expire_leases(self.db, now)?;
        let id = self.db.with_tx(|_| {
            let open = self.open()?.pop();
            if open.is_none() && self.touch {
                self.touch_session(&w, now)?;
            }
            let id = match open {
                Some(o) => o.id,
                None => self.txn_id(&w, now)?,
            };
            self.renew(policy.lease_ttl_ms, now)?;
            Ok(id)
        })?;
        let txn = self.db.get_txn(id)?.ok_or_else(|| crate::util::other("no transaction"))?;
        let due = RefreshTarget { txn, target: t, tip, head: w.head.clone() };
        let opts = RefreshOptions { workspace: &self.workspace, session: Some(&self.session), call_id: None, mode: RefreshMode::Auto, automatic: false, digest: policy.signals.sync_digest, now, deadline: now + 30_000, elsewhere: None };
        self.sync_now(&due, &opts)
    }

    /// The sync of `due`: its result, also when the merge was made and the store then refused to record it (the
    /// record is kept in the state directory and recorded at a later call, [`Work::record_deferred`]): the merge is in
    /// git, and the caller is told (spec/sdk.md, "sync").
    fn sync_now(&self, due: &RefreshTarget, opts: &RefreshOptions) -> StoreResult<SyncResult> {
        mascc_stig_store::inject_busy(false);
        let r = sync_work(self.db, self.ctx, due, opts);
        // Test only (MASCC_TEST_BUSY_AFTER): the injected busy store ends with the sync step, as a hook's ends with its event.
        mascc_stig_store::inject_busy(false);
        let (r, unqueued) = r?;
        if let Some(u) = unqueued {
            let why = match u.record.keep(&self.ctx.data_dir) {
                Ok(()) => "its record is kept and recorded at a later call".to_string(),
                Err(e) => format!("its record could not be kept for later: {e}"),
            };
            mascc_stig_core::home::log_error(Some(&self.ctx.data_dir), &format!("{} (the sync merged {} into the workspace; {why})", u.error, due.target));
        }
        Ok(r)
    }

    /// Record the syncs whose record the store refused ([`record_deferred`]), before what reads them; a store still
    /// busy leaves them for a later call.
    fn record_deferred(&self) {
        let _ = record_deferred(self.db, &self.ctx.data_dir);
    }

    /// The SDK's read(target, { isolation: 'read-uncommitted' }): look, record the dirty read, and its text.
    pub fn read(&self, target: &str, policy: &Policy, now: i64) -> StoreResult<(UncommittedRead, String)> {
        let r = peek_at(Some(self.db), self.ctx, &self.workspace, target, &PeekOptions { git: true, cwd: None }, None)?;
        let w = self.where_now();
        mascc_stig_store::lease::expire_leases(self.db, now)?;
        self.db.with_tx(|db| {
            if self.touch {
                self.touch_session(&w, now)?;
            }
            let txn_id = self.txn_id(&w, now)?;
            // A program that reads the other version to use it: a real read (source 'read').
            record_peek(db, &Reader { txn_id, session_id: Some(self.session.clone()), workspace_root: self.root().to_string() }, &r, None, now, LookKind::Read)?;
            self.renew(policy.lease_ttl_ms, now)?;
            Ok(())
        })?;
        let text = format_peek(&r, now);
        Ok((r, text))
    }

    /// The SDK's invalidations(): one delivery, with the revision it was computed at.
    pub fn invalidations(&self, policy: &Policy, now: i64, o: &TakeOptions) -> StoreResult<Warnings> {
        mascc_stig_store::lease::expire_leases(self.db, now)?;
        self.record_deferred();
        self.db.with_tx(|db| {
            if self.touch {
                self.renew(policy.lease_ttl_ms, now)?;
            }
            let mut out = self.take_with(policy, self.last_call.get(), now, false, o)?;
            let as_of = db.current_revision()?;
            out.as_of = Some(as_of);
            for w in &mut out.list {
                w.as_of = Some(as_of);
            }
            Ok(out)
        })
    }

    /// An observation as accesses (as the hooks record the same tool calls), the texts it carries, its tool and input.
    fn to_accesses(&self, o: &Observation) -> (Vec<AccessRecord>, Vec<String>, String, Value) {
        // Every root a path may be in, the attached directories too (an attached work's own files are of its workspace,
        // never `external`: an external access is dropped from the log, so another host would never learn of it).
        let roots = self.ctx.roots();
        let abs = |p: &str| if p.starts_with('/') { mascc_stig_lang::extract::resolve("/", p) } else { mascc_stig_lang::extract::resolve(self.root(), p) };
        // A workspace of another machine (a clone joined to this coordinator): its paths name its own files, which are
        // not among this machine's directories (and are never read here).
        let elsewhere = !self.workspace.is_here();
        let own_root = format!("{}/", self.root().trim_end_matches('/'));
        let own_real = real_path_loose(self.root());
        let file_at = |p: &str| -> (ResourceKey, Option<String>) {
            let a = abs(p);
            if elsewhere {
                if let Some(rel) = a.strip_prefix(&own_root) {
                    return (ResourceKey::file("repo", rel), Some(self.workspace.id.clone()));
                }
            }
            let found = locate(&a, &roots);
            // The work's own directory, which a context made before it was attached doesn't know (a long-lived
            // server's): its files are its own, unless a workspace nested inside it holds the path.
            if !found.as_ref().is_some_and(|l| l.workspace_root.starts_with(&own_real)) {
                if let Ok(rel) = real_path_loose(&a).strip_prefix(&own_real) {
                    let rel = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
                    return (ResourceKey::file("repo", &rel), Some(self.workspace.id.clone()));
                }
            }
            match found {
                Some(l) => (ResourceKey::file("repo", &l.rel), Some(self.ctx.workspace_at(&l.workspace_root).id)),
                None => (ResourceKey::file("external", &a), None),
            }
        };
        let oid = |t: &str| mascc_stig_core::home::blob_oid(t.as_bytes());
        let via = |extra: Vec<(&str, Value)>| -> Map<String, Value> {
            let mut m = Map::new();
            m.insert("via".into(), json!("sdk"));
            for (k, v) in extra {
                m.insert(k.into(), v);
            }
            m
        };
        match o {
            Observation::Read { path, lines, content, version_before } => {
                let disk = if content.is_none() && !elsewhere { Some(mascc_stig_lang::extract::snapshot(&abs(path))) } else { None };
                let text = content.clone().or_else(|| disk.as_ref().and_then(|d| d.1.clone()));
                let n = text.as_deref().map(mascc_stig_core::ranges::count_lines);
                let range = lines.or(match n {
                    Some(n) if n > 0 => Some((1, n)),
                    _ => None,
                });
                let (res, wt) = file_at(path);
                let mut a = AccessRecord::new(AccessMode::Read);
                a.resource = Some(res);
                a.workspace_id = wt;
                a.line_start = range.map(|r| r.0);
                a.line_end = range.map(|r| r.1);
                a.version_before = version_before.clone().or_else(|| text.as_deref().map(oid)).or_else(|| disk.as_ref().and_then(|d| d.0.oid.clone()));
                a.detail = Some(via(vec![]));
                let mut input = Map::new();
                input.insert("file_path".into(), json!(path));
                if let Some((s, e)) = lines {
                    input.insert("lines".into(), json!([s, e]));
                }
                (vec![a], text.into_iter().collect(), "sdk:read".into(), Value::Object(input))
            }
            Observation::Write { path, before, after, lines, old_lines, version_before, version_after, tool } => {
                let disk = if after.is_none() && !elsewhere { Some(mascc_stig_lang::extract::snapshot(&abs(path))) } else { None };
                let after_t: Option<String> = match after {
                    Some(a) => a.clone(),
                    None => disk.as_ref().filter(|d| d.0.exists).and_then(|d| d.1.clone()),
                };
                let before_t: Option<String> = before.clone().flatten();
                let (res, wt) = file_at(path);
                let mut rec = AccessRecord::new(AccessMode::Write);
                rec.resource = Some(res);
                rec.workspace_id = wt;
                rec.version_before = version_before.clone().or_else(|| before_t.as_deref().map(oid));
                rec.version_after = version_after.clone().or_else(|| after_t.as_deref().map(oid)).or_else(|| disk.as_ref().and_then(|d| d.0.oid.clone()));
                let (tool_name, input) = match tool {
                    Some((n, i)) => (n.clone(), i.clone()),
                    None => ("sdk:write".to_string(), json!({ "file_path": path })),
                };
                let texts: Vec<String> = [before_t.clone(), after_t.clone()].into_iter().flatten().collect();
                let accesses = if lines.is_some() || old_lines.is_some() {
                    let mut a = rec.clone();
                    a.line_start = lines.map(|l| l.0);
                    a.line_end = lines.map(|l| l.1);
                    a.old_start = old_lines.map(|l| l.0);
                    a.old_end = old_lines.map(|l| l.1);
                    a.detail = Some(via(vec![]));
                    vec![a]
                } else if let (Some(b), Some(af)) = (&before_t, &after_t) {
                    mascc_stig_core::linediff::changed_ranges(b, af)
                        .into_iter()
                        .map(|h| {
                            let mut a = rec.clone();
                            a.line_start = h.new.map(|n| n.0);
                            a.line_end = h.new.map(|n| n.1);
                            a.old_start = Some(h.old.0);
                            a.old_end = Some(h.old.1);
                            a.detail = Some(via(vec![("source", json!("diff"))]));
                            a
                        })
                        .collect()
                } else if after_t.is_none() {
                    let n = before_t.as_deref().map(mascc_stig_core::ranges::count_lines).unwrap_or(0);
                    let mut a = rec.clone();
                    a.old_start = (n > 0).then_some(1);
                    a.old_end = (n > 0).then_some(n);
                    a.detail = Some(via(vec![("deleted", json!(true))]));
                    vec![a]
                } else {
                    let n = mascc_stig_core::ranges::count_lines(after_t.as_deref().unwrap_or(""));
                    let mut a = rec.clone();
                    a.line_start = (n > 0).then_some(1);
                    a.line_end = (n > 0).then_some(n);
                    let created = if matches!(before, Some(None)) { json!(true) } else { Value::Null };
                    a.detail = Some(via(vec![("created", created), ("ranges", json!("whole"))]));
                    vec![a]
                };
                (accesses, texts, tool_name, input)
            }
            Observation::Search { pattern, matches, path, glob } => {
                // Recorded as the hooks record Grep and Glob, so that landing re-runs it the same way (phantoms).
                let root = abs(path.as_deref().unwrap_or("."));
                let portable = |p: &str| -> (String, &'static str, Option<String>) {
                    match locate(p, &roots) {
                        Some(l) => (if l.rel.is_empty() { ".".into() } else { l.rel }, "repo", Some(self.ctx.workspace_at(&l.workspace_root).id)),
                        None => (mascc_stig_lang::extract::resolve("/", p), "external", None),
                    }
                };
                let at = portable(&root);
                let predicate = if *glob {
                    mascc_stig_lang::js::stable_json(&json!({ "tool": "Glob", "pattern": pattern, "path": at.0 }))
                } else {
                    mascc_stig_lang::js::stable_json(&json!({ "tool": "Grep", "pattern": pattern, "path": at.0, "glob": null, "type": null, "output_mode": "files_with_matches", "i": null, "multiline": null }))
                };
                let mut found: Vec<String> = matches.iter().map(|f| portable(&if f.starts_with('/') { f.clone() } else { mascc_stig_lang::extract::resolve(&root, f) }).0).collect();
                found.sort_by(|a, b| mascc_stig_lang::js::utf16_cmp(a, b));
                let mut a = AccessRecord::new(AccessMode::Predicate);
                a.resource = Some(ResourceKey::predicate(at.1, predicate));
                a.workspace_id = at.2.clone();
                let mut d = Map::new();
                d.insert("matches".into(), json!(found.iter().take(MAX_MATCHES).collect::<Vec<_>>()));
                d.insert("count".into(), json!(found.len()));
                d.insert("truncated".into(), json!(found.len() > MAX_MATCHES));
                d.insert("via".into(), json!("sdk"));
                a.detail = Some(d);
                (vec![a], vec![], if *glob { "sdk:glob".into() } else { "sdk:grep".into() }, json!({ "pattern": pattern, "path": path.as_deref().unwrap_or(".") }))
            }
        }
    }
}

/// Deep copy with every string longer than max cut to max chars plus a marker (UTF-16 lengths, as the TypeScript build).
pub fn truncate_strings(v: &Value, max: usize) -> Value {
    match v {
        Value::String(s) => {
            let n = mascc_stig_lang::js::utf16_len(s);
            if n > max {
                Value::String(format!("{}…[+{} chars]", mascc_stig_lang::js::slice_utf16_prefix(s, max), n - max))
            } else {
                v.clone()
            }
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| truncate_strings(x, max)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), truncate_strings(x, max))).collect()),
        _ => v.clone(),
    }
}

/// A delivery's warnings as the text lines the agent reads (`- [high] …` and the lines under each), with their ids:
/// what a clone of another machine's hook shows from its cache.
pub fn render_rows(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, rows: &[NotificationRow], now: i64) -> StoreResult<Vec<(i64, String)>> {
    let mut memo = crate::envelope::Memo::default();
    let mut out = Vec::new();
    for n in rows {
        let mut w = to_warning(db, Some(ctx), n, &mut memo, now)?;
        no_peek(&mut w, policy);
        out.push((n.id, crate::live::notice_line(&w.notice())));
    }
    Ok(out)
}

/// With `warn.uncommitted` false, a warning does not tell the agent to look at other work's uncommitted changes.
pub fn no_peek(w: &mut Warning, policy: &Policy) {
    if !policy.warn.uncommitted {
        if let Some(e) = w.envelope.as_mut() {
            if e.todo.as_deref().is_some_and(|t| t.contains("mascc diff")) {
                e.todo = e.todo.as_deref().map(|t| crate::envelope::without_hint(t).to_string());
            }
        }
    }
}

/// A stored notification as the harness sees it, with its envelope (made now) and the hunks it carries.
pub fn to_warning(db: &SqliteStore, ctx: Option<&RepoContext>, n: &NotificationRow, memo: &mut crate::envelope::Memo, now: i64) -> StoreResult<Warning> {
    let d: Value = n.detail_json.as_deref().and_then(|d| serde_json::from_str(d).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let lead = d.get("changes").and_then(Value::as_array).and_then(|a| a.first());
    let symbol = lead.and_then(|l| l.get("symbol")).and_then(Value::as_str).map(str::to_string);
    let facet = lead.and_then(|l| l.get("facets")).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).map(str::to_string);
    let mut workspace = d.get("source_workspace").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    if workspace.is_none() {
        if let Some(t) = n.source_txn {
            workspace = db.get_txn(t)?.map(|t| t.workspace.locator);
        }
    }
    let mut agent = None;
    if let Some(src) = &n.source_session {
        let s = db.get_session(src)?;
        let label = match &s {
            Some(s) => match &s.label {
                Some(l) => Some(l.clone()),
                None => match &s.parent_id {
                    Some(p) => db.get_session(p)?.and_then(|ps| ps.label),
                    None => None,
                },
            },
            None => None,
        };
        agent = Some(agent_label(label.as_deref(), src));
    }
    let read = invalidated_read(db, n, &d, symbol.as_deref())?;
    // Another work of the reader's own agent is named as such.
    let mut text = n.message.clone();
    if let Some((label, title)) = crate::own::reader_own_work(db, n)? {
        text = crate::own::rewrite(&text, &label, title.as_deref());
    }
    // An attached work's agent: no codes a person would have to look up (crate::plain).
    let plain = crate::plain::reader(db, n)?;
    if let Some(requester) = &plain {
        text = crate::plain::text(&text, requester.as_deref());
    }
    Ok(Warning {
        kind: n.kind.clone(),
        severity: n.severity.clone(),
        path: n.path.clone(),
        symbol,
        facet,
        from_agent: agent,
        from_workspace: workspace,
        text,
        relevant: d.get("relevant") != Some(&Value::Bool(false)),
        created_at: n.created_at,
        read,
        as_of: None,
        envelope: crate::envelope::of(db, ctx, n, memo, now)?.map(|mut e| {
            // Another user's work shown by name only (warn.other_users names): no command with code in it either.
            if n.message.contains(crate::privacy::NAMES_ONLY) {
                e.todo = e.todo.map(|t| crate::envelope::without_hint(&t).to_string());
            }
            e
        }),
        hunks: d.get("hunks").and_then(Value::as_array).map(|a| a.iter().filter_map(crate::names::ShownHunk::from_json).collect()).unwrap_or_default(),
        more_hunks: d.get("more_hunks").and_then(Value::as_u64).unwrap_or(0) as usize,
        delivery: String::new(),
        tier: String::new(),
        plain: plain.is_some(),
    })
}

/// Which read (or call) of the recipient's transaction a notice invalidates, with the version it read and the new one.
fn invalidated_read(db: &SqliteStore, n: &NotificationRow, d: &Value, symbol: Option<&str>) -> StoreResult<Option<Value>> {
    let (Some(path), Some(rtxn)) = (&n.path, n.recipient_txn) else { return Ok(None) };
    let range = |x: Option<&Value>| -> Value {
        match x.and_then(Value::as_array) {
            Some(a) if a.len() == 2 && a.iter().all(Value::is_number) => json!([a[0], a[1]]),
            _ => Value::Null,
        }
    };
    let my_read: Option<(Option<String>, Option<i64>, Option<i64>)> = db
        .conn()
        .prepare_cached(
            "SELECT a.version_before, a.line_start, a.line_end FROM access a JOIN call c ON c.id = a.call_id
              JOIN resource r ON r.id = a.resource_id WHERE c.txn_id = ? AND a.mode = 'read' AND r.kind = 'file' AND r.path = ? ORDER BY a.id DESC LIMIT 1",
        )?
        .query_row(mascc_stig_store::rusqlite::params![rtxn, path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let mut version_now: Option<String> = None;
    if let Some(sc) = n.source_call {
        version_now = db
            .one::<Option<String>>(
                "SELECT a.version_after FROM access a JOIN resource r ON r.id = a.resource_id WHERE a.call_id = ? AND a.mode = 'write' AND r.path = ? ORDER BY a.id DESC LIMIT 1",
                mascc_stig_store::rusqlite::params![sc, path],
            )?
            .flatten();
    }
    if version_now.as_deref().is_none_or(str::is_empty) {
        if let Some(c) = d.get("other").and_then(|o| o.get("commits")).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str) {
            version_now = Some(c.to_string());
        }
    }
    let version_read = my_read.as_ref().and_then(|r| r.0.clone());
    if let Some(u) = d.get("use").filter(|u| u.get("path").is_some_and(Value::is_string)) {
        return Ok(Some(json!({
            "path": path, "symbol": symbol, "via": "call", "lines": range(u.get("range")), "usePath": u.get("path"), "versionRead": version_read, "versionNow": version_now,
        })));
    }
    let mut lines = range(d.get("mine"));
    if lines.is_null() {
        lines = range(d.get("lines"));
    }
    if lines.is_null() {
        if let Some((_, Some(s), Some(e))) = &my_read {
            lines = json!([s, e]);
        }
    }
    Ok(Some(json!({ "path": path, "symbol": symbol, "via": "read", "lines": lines, "versionRead": version_read, "versionNow": version_now })))
}
