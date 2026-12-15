//! The event stream of a repository (spec/grpc.md "Events"; docs/events.md): what applications follow without
//! polling, derived from the store's rows, which carry revisions. `mascc serve`'s `Events` call and `mascc events`
//! read it with a [`Reader`]: a replay from a revision, then the rows as they come, in revision order.
//!
//! Where each event comes from:
//!
//! | event | rows |
//! |---|---|
//! | `begun`, `ended` | `txn_event` `begin`; `commit` (status `landed`), `abort` (status `aborted`) |
//! | `read`, `wrote` | `access` rows of mode `read` and `write` (with their `call` and `resource`), coalesced |
//! | `synced` | `txn_event` `refresh` |
//! | `warned` | `notification` rows that hold a finding (not the notices `checkpoint`, `landing`, `refresh`) |
//! | `ready` | `txn_event` `prepare`; a readiness probe (`ready`) that found the work ready when the last did not |
//! | `invalidated` | `txn_event` `unprepare`; a probe that found the work no longer ready |
//! | `landing` | `txn_event` `landing` (a landing started) |
//! | `landed`, `rejected`, `deferred` | `txn_event` `outcome` (the landing's result, summary, files, checks, findings); a `commit` with no outcome before it (work found on the target) is `landed` too |
//! | `policy` | `lifecycle` `PolicyChanged` (mascc-stig-check `policy_watch`): the repository's policy changed; no work |
//! | `state` | `txn_event` `state` (mascc-stig-check `state`): where the work stands against its target changed; `lifecycle` `BranchState`: the state of a branch no work is on (no work): at the outer level after a fetch, at the inner level a workspace's branch with no work yet when its target moved. Only to subscribers that ask for the kind |
//! | `target-moved` | `lifecycle` `TargetMoved` (mascc-stig-check `state`): a target branch moved (`from`, `to`, `who`, and a landing's `sentence`); no work. Only to subscribers that ask for the kind |
//! | `peeked` | `peek` rows: the work looked at another work's unlanded changes (`mascc diff --uncommitted`: no dependency), read it (the SDK's `read`, a Read in its workspace), or a delivered warning showed it. Only to subscribers that ask for the kind |
//!
//! Every event has the revision of the newest row it reports; the stream is in revision order (events of one revision
//! together, in the order of their rows). A reader resumes from a revision R: it gets every event whose revision is
//! greater than R, once.
//!
//! **Coalescing.** The reads (and the writes) of one work become one event for as long as nothing else happens to that
//! work, within `coalesce_ms` of the first of them and within one reading of the store: a burst of tool calls is a few
//! events, each listing the files (lines merged; symbols with `attention: symbols`). With `coalesce_ms` 0, each call's
//! reads (and writes) are one event. How rows are grouped can differ
//! between a live reading and a replay of the same revisions; which rows are reported, and that each is reported once,
//! does not.
//!
//! **Privacy.** With `signals.events: owners` (the `isolation` profile's), the attention of open work (`read`,
//! `wrote`, `peeked`, `warned`, `synced`, `invalidated`) goes only to its owner and to the `signals.observers`; others get
//! `begun`, `ended`, `ready`, `landing`, `landed`, `rejected`, `deferred`. Work that landed is on the target and is
//! never private. A `state` event goes to everyone, without what open work changes (`ahead`, `fits`) for those who may
//! not see its attention. A warning about another user's open work is shown as `warn.other_users` says (privacy.rs). Each
//! event is judged by the `signals.events` and `signals.observers` in force at its revision (the recorded policy
//! changes; after the last one, the policy files): a replay shows what was shown live.

use std::collections::{BTreeSet, HashMap};

use mascc_stig_check::land::first_sentence;
use mascc_stig_check::RepoContext;
use mascc_stig_core::NotificationRow;
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{FromRow, SqliteStore, StoreOptions, StoreResult};
use serde_json::{json, Map, Value};

use crate::envelope;
use crate::privacy;

/// Every event kind, in the order the spec lists them. `gap` is not one: it is what a server sends a reader it had to
/// leave behind.
pub const KINDS: &[&str] = &["begun", "ended", "read", "wrote", "synced", "warned", "ready", "invalidated", "landing", "landed", "rejected", "deferred", "policy", "state", "target-moved", "peeked"];

/// The kinds a subscriber gets only when it names them (`kinds`): a stream that names none is the one it always was.
pub const OPT_IN_KINDS: &[&str] = &["state", "target-moved", "peeked"];

/// The kinds every subscriber sees of open work, also with `signals.events: owners`.
pub const PUBLIC_KINDS: &[&str] = &["begun", "ended", "ready", "landing", "landed", "rejected", "deferred", "policy", "state", "target-moved"];

/// The kinds that are about the repository, not a work: no work filter drops them.
pub const REPOSITORY_KINDS: &[&str] = &["policy", "target-moved"];

/// The `lifecycle` event of the state of a branch no work is on.
const BRANCH_STATE: &str = mascc_stig_check::state::BRANCH_STATE_EVENT;
/// The `lifecycle` event of a target's move.
const TARGET_MOVED: &str = mascc_stig_check::state::TARGET_MOVED_EVENT;

/// The notices that are no finding: a `notification` of these kinds is no `warned` event.
const NOTICES: &[&str] = &["checkpoint", "landing", "refresh"];

/// The default `coalesce_ms`.
pub const DEFAULT_COALESCE_MS: i64 = 250;

/// How fine the attention events are (`attention`): none, the files and lines, or also the symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Attention {
    Off,
    #[default]
    Files,
    Symbols,
}

impl Attention {
    pub const NAMES: &'static [&'static str] = &["off", "files", "symbols"];

    pub fn parse(s: &str) -> Option<Attention> {
        match s {
            "off" => Some(Attention::Off),
            "files" => Some(Attention::Files),
            "symbols" => Some(Attention::Symbols),
            _ => None,
        }
    }
}

/// What a subscriber asks for, and who it is.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Only these kinds (None: the default ones, every kind but the opt-in ones).
    pub kinds: Option<Vec<String>>,
    /// And these kinds too (`also`): with `kinds` None, the default ones plus these, so that a subscriber that opts in
    /// to a kind still gets every default kind, also one added later.
    pub also: Vec<String>,
    /// Only the events of this work (its transaction), of this task, of this owner's work, of this workspace (its id
    /// or its name).
    pub txn: Option<i64>,
    pub task: Option<String>,
    pub owner: Option<String>,
    pub workspace: Option<String>,
    pub attention: Attention,
    /// How long a burst of reads (or writes) of one work may last and still be one event (0: one event per call).
    pub coalesce_ms: i64,
    /// The subscriber's user, for `signals.events`.
    pub reader: String,
}

impl Options {
    /// Is the kind wanted at all (before privacy and the work filters)?
    fn wants_kind(&self, kind: &str) -> bool {
        if matches!(kind, "read" | "wrote") && self.attention == Attention::Off {
            return false;
        }
        self.also.iter().any(|x| x == kind)
            || match &self.kinds {
                None => !OPT_IN_KINDS.contains(&kind),
                Some(k) => k.iter().any(|x| x == kind),
            }
    }

    /// The kinds this stream carries (the `started` response's `kinds`), in the spec's order.
    pub fn carried(&self) -> Vec<String> {
        KINDS.iter().filter(|k| self.wants_kind(k)).map(|k| k.to_string()).collect()
    }
}

/// A `peek` row: a work's look at another work's unlanded changes.
struct Peek {
    id: i64,
    rev: i64,
    txn: i64,
    peer: i64,
    path: String,
    symbol: Option<String>,
    source: String,
    ts: i64,
}

/// One row the stream reports, before coalescing: its order key (revision, table, row id) and what it says.
struct Item {
    key: (i64, u8, i64),
    txn: Option<i64>,
    ts: i64,
    what: What,
}

enum What {
    /// An event, as it is (kind, fields).
    Event(&'static str, Map<String, Value>),
    /// A read or a write of a file by a call.
    Touch { write: bool, call: i64, path: String, symbol: Option<String>, lines: Option<(i64, i64)> },
}

/// An `access` row of a read or a write, with its call and resource.
struct Access {
    id: i64,
    rev: i64,
    mode: String,
    lines: Option<(i64, i64)>,
    txn: i64,
    ts: i64,
    call: i64,
    rkind: String,
    path: String,
    symbol: String,
    /// The version it read or wrote, and its workspace.
    blob: Option<String>,
    ws: Option<String>,
}

/// An event before the work is known: its transaction, revision, time, kind and fields.
type Raw = (Option<i64>, i64, i64, &'static str, Map<String, Value>);

/// A [`Raw`] event with the order key of its last row.
type Keyed = ((i64, u8, i64), Option<i64>, i64, &'static str, Map<String, Value>);

/// The touches of one work coalesced into one event.
struct Group {
    write: bool,
    txn: i64,
    first_key: (i64, u8, i64),
    last_key: (i64, u8, i64),
    first_ts: i64,
    last_ts: i64,
    calls: BTreeSet<i64>,
    last_call: i64,
    /// In the order first touched.
    files: Vec<FileTouch>,
}

/// One file of a [`Group`]: its line ranges (None: the whole file) and symbols.
struct FileTouch {
    path: String,
    lines: Option<Vec<(i64, i64)>>,
    symbols: BTreeSet<String>,
}

impl Group {
    fn add(&mut self, key: (i64, u8, i64), ts: i64, call: i64, path: String, symbol: Option<String>, lines: Option<(i64, i64)>) {
        self.last_key = key;
        self.last_ts = self.last_ts.max(ts);
        self.calls.insert(call);
        self.last_call = call;
        let i = match self.files.iter().position(|f| f.path == path) {
            Some(i) => i,
            None => {
                self.files.push(FileTouch { path, lines: Some(vec![]), symbols: BTreeSet::new() });
                self.files.len() - 1
            }
        };
        let f = &mut self.files[i];
        if let Some(s) = symbol {
            f.symbols.insert(s);
        }
        match (lines, &mut f.lines) {
            (None, l) => *l = None,
            (Some(r), Some(v)) => v.push(r),
            (Some(_), None) => {}
        }
    }

    fn into_event(self, symbols: bool) -> (i64, (i64, u8, i64), i64, Map<String, Value>) {
        let files: Vec<Value> = self
            .files
            .into_iter()
            .map(|FileTouch { path, lines, symbols: syms }| {
                let mut o = Map::new();
                o.insert("path".into(), json!(path));
                o.insert("lines".into(), lines.map(|v| json!(merge(v).into_iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>())).unwrap_or(Value::Null));
                if symbols {
                    o.insert("symbols".into(), json!(syms.into_iter().collect::<Vec<_>>()));
                }
                Value::Object(o)
            })
            .collect();
        let mut m = Map::new();
        m.insert("files".into(), Value::Array(files));
        m.insert("calls".into(), json!(self.calls.len()));
        m.insert("fromRevision".into(), json!(self.first_key.0));
        (self.txn, self.last_key, self.last_ts, m)
    }
}

/// Line ranges merged (overlapping or adjacent), in order.
fn merge(mut v: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    v.sort();
    let mut out: Vec<(i64, i64)> = vec![];
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 + 1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn detail(text: Option<String>) -> Value {
    text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Was a readiness probe's result "ready to land" (it would land whole)? As autoland's `is_ready`.
fn probe_ready(d: &Value) -> bool {
    d.get("result").and_then(Value::as_str) == Some("would-land") && d.get("held").and_then(Value::as_i64).unwrap_or(0) == 0
}

/// The subscriber's view of the repository's policy files (never a connection's: a reader can't lift it itself).
struct Sight {
    events_all: bool,
    observer: bool,
    other_users: privacy::Sight,
}

impl Sight {
    /// The sight a recorded policy change says was in force (mascc-stig-check `policy_watch::History`).
    fn of_state(s: &Value, reader: &str) -> Sight {
        Sight {
            events_all: s["events"].as_str() != Some("owners"),
            observer: s["observers"].as_array().is_some_and(|o| o.iter().any(|x| x.as_str() == Some(reader))),
            other_users: privacy::Sight::of(s["other_users"].as_str().unwrap_or("all")),
        }
    }

    fn read(ctx: &RepoContext, reader: &str) -> Sight {
        match mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir) {
            Ok(p) => Sight {
                events_all: p.signals.events != "owners",
                observer: p.signals.observers.iter().any(|o| o == reader),
                other_users: privacy::Sight::of(p.warn.other_users),
            },
            // A policy that doesn't parse: the strictest reading.
            Err(_) => Sight { events_all: false, observer: false, other_users: privacy::Sight::Names },
        }
    }
}

/// Reads a repository's events from its store, from a revision on.
pub struct Reader {
    db: SqliteStore,
    ctx: RepoContext,
    o: Options,
    /// Every event with a revision up to this one has been read.
    cursor: i64,
    /// The highest `txn_event` and `access` ids read (their ids grow with their revisions, and neither is deleted):
    /// a later reading looks only above them. None before the first reading.
    high: Option<(i64, i64)>,
    works: HashMap<i64, Map<String, Value>>,
    memo: envelope::Memo,
    /// The symbols of file versions (by blob id), for `attention: symbols`.
    symbols: HashMap<String, Vec<mascc_stig_lang::symbols::CodeSymbol>>,
}

impl Reader {
    /// A reader of the store of `ctx`, from the revision `since` (None: the store's revision now; a negative one: 0).
    pub fn open(ctx: &RepoContext, o: Options, since: Option<i64>) -> StoreResult<Reader> {
        let db = SqliteStore::open(&ctx.db_path, StoreOptions::default())?;
        let cursor = match since {
            Some(r) => r.max(0),
            None => revision(&db)?,
        };
        Ok(Reader { db, ctx: ctx.clone(), o, cursor, high: None, works: HashMap::new(), memo: envelope::Memo::default(), symbols: HashMap::new() })
    }

    /// Every event up to this revision has been read.
    pub fn cursor(&self) -> i64 {
        self.cursor
    }

    /// The events after the cursor up to the store's revision now, in order; the cursor moves to that revision.
    pub fn poll(&mut self) -> StoreResult<Vec<Value>> {
        // One snapshot: the revision and the rows up to it.
        self.db.conn().execute_batch("BEGIN")?;
        let read = (|| -> StoreResult<(i64, Option<Vec<Item>>)> {
            let hi = revision(&self.db)?;
            if hi <= self.cursor {
                return Ok((hi, None));
            }
            Ok((hi, Some(self.rows(hi)?)))
        })();
        let _ = self.db.conn().execute_batch("COMMIT");
        let (hi, items) = read?;
        let Some(items) = items else {
            if hi < self.cursor {
                // The store was replaced by an older one: follow it from its revision.
                self.cursor = hi;
                self.high = None;
            }
            return Ok(vec![]);
        };
        self.cursor = hi;
        let events = coalesce(items, self.o.attention == Attention::Symbols, self.o.coalesce_ms);
        let now = Sight::read(&self.ctx, &self.o.reader);
        let history = mascc_stig_check::policy_watch::History::load(&self.db)?;
        let mut out = Vec::with_capacity(events.len());
        for (txn, rev, ts, kind, mut fields) in events {
            if !self.o.wants_kind(kind) {
                continue;
            }
            let work = match txn {
                Some(t) => self.work(t)?,
                None => None,
            };
            // A repository's event (and a branch's state at the outer level) has no work: no work filter drops it.
            let of_repository = REPOSITORY_KINDS.contains(&kind) || (kind == "state" && txn.is_none());
            if !of_repository && !self.wanted(work.as_ref()) {
                continue;
            }
            // Who saw what then: the policy in force at the event's revision.
            let then = history.at(rev).map(|s| Sight::of_state(s, &self.o.reader));
            let sight = then.as_ref().unwrap_or(&now);
            if !self.may_see(sight, kind, txn, work.as_ref())? {
                continue;
            }
            if kind == "warned" && !self.screen_warning(sight, &mut fields)? {
                continue;
            }
            if kind == "state" && txn.is_some() && !self.may_see(sight, "read", txn, work.as_ref())? {
                // What open work changes stays its owner's (mascc-stig-check `state::for_reader`).
                if let Some(Value::Object(st)) = fields.get_mut("state") {
                    for k in mascc_stig_check::state::PRIVATE_FIELDS {
                        st.insert((*k).into(), Value::Null);
                    }
                    st.insert("private".into(), json!(mascc_stig_check::state::PRIVATE_FIELDS));
                }
            }
            let mut e = Map::new();
            e.insert("revision".into(), json!(rev));
            e.insert("kind".into(), json!(kind));
            e.insert("ts".into(), json!(ts));
            e.insert("work".into(), work.map(Value::Object).unwrap_or(Value::Null));
            e.extend(fields);
            out.push(Value::Object(e));
        }
        Ok(out)
    }

    /// The rows with a revision in (cursor, hi], in order.
    fn rows(&mut self, hi: i64) -> StoreResult<Vec<Item>> {
        let lo = self.cursor;
        let (he, ha) = self.high.unwrap_or((-1, -1));
        let c = self.db.conn();
        let mut items: Vec<Item> = vec![];
        let mut max_e = he;
        let mut max_a = ha;
        let mut pending: Vec<(i64, i64, i64, String, i64, Value)> = vec![];
        {
            let mut st = c.prepare_cached("SELECT id, rev, txn_id, kind, ts, detail_json FROM txn_event WHERE id > ?1 AND rev > ?2 AND rev <= ?3 ORDER BY rev, id")?;
            let rows = st.query_map(params![he, lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?)))?;
            for r in rows {
                let (id, rev, txn, kind, ts, d) = r?;
                max_e = max_e.max(id);
                pending.push((id, rev, txn, kind, ts, detail(d)));
            }
        }
        for (id, rev, txn, kind, ts, d) in pending {
            if kind == "commit" && !self.has_outcome(txn, id)? {
                // Work found on the target and recorded as done, with no landing of mascc's: landed, before its end.
                let target = d.get("target").cloned().unwrap_or(Value::Null);
                let summary = match target.as_str() {
                    Some(t) => format!("The changes landed in {t}."),
                    None => "The changes landed.".to_string(),
                };
                let candidate = d.get("landed").cloned().unwrap_or(Value::Null);
                let fields = obj(json!({ "result": "landed", "target": target, "candidate": candidate, "summary": summary, "files": [], "checks": [], "findings": [], "via": d.get("via").cloned().unwrap_or(Value::Null) }));
                items.push(Item { key: (rev, 0, id), txn: Some(txn), ts, what: What::Event("landed", fields) });
            }
            if let Some((name, fields)) = self.txn_event(id, txn, &kind, &d)? {
                items.push(Item { key: (rev, 0, id), txn: Some(txn), ts, what: What::Event(name, fields) });
            }
        }
        if self.o.attention != Attention::Off && (self.o.wants_kind("read") || self.o.wants_kind("wrote")) {
            let mut st = c.prepare_cached(
                "SELECT a.id, a.rev, a.mode, a.line_start, a.line_end, c.txn_id, COALESCE(c.ts_post, c.ts_pre, 0), c.id, r.kind, r.path, r.symbol,
                        CASE a.mode WHEN 'write' THEN a.version_after ELSE COALESCE(a.version_after, a.version_before) END, a.workspace_id
                   FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
                  WHERE a.id > ?1 AND a.rev > ?2 AND a.rev <= ?3 AND a.mode IN ('read', 'write') AND c.txn_id IS NOT NULL
                    AND r.scope = 'repo' AND r.kind IN ('file', 'symbol') AND r.path <> ''
                  ORDER BY a.rev, a.id",
            )?;
            let rows = st.query_map(params![ha, lo, hi], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                ))
            })?;
            let mut found: Vec<Access> = vec![];
            for r in rows {
                let (id, rev, mode, ls, le, txn, ts, call, rkind, path, symbol, blob, ws) = r?;
                let lines = match (ls, le) {
                    (Some(a), Some(b)) => Some((a.min(b), a.max(b))),
                    (Some(a), None) => Some((a, a)),
                    _ => None,
                };
                found.push(Access { id, rev, mode, lines, txn, ts, call, rkind, path, symbol, blob, ws });
            }
            drop(st);
            for Access { id, rev, mode, lines, txn, ts, call, rkind, path, symbol, blob, ws } in found {
                max_a = max_a.max(id);
                let write = mode == "write";
                if !self.o.wants_kind(if write { "wrote" } else { "read" }) {
                    continue;
                }
                let mut symbols: Vec<String> = (rkind == "symbol" && !symbol.is_empty()).then_some(symbol).into_iter().collect();
                if symbols.is_empty() && self.o.attention == Attention::Symbols {
                    if let (Some(b), Some(l)) = (blob.as_deref(), lines) {
                        symbols = self.symbols_at(b, ws.as_deref(), &path, l);
                    }
                }
                if symbols.is_empty() {
                    items.push(Item { key: (rev, 1, id), txn: Some(txn), ts, what: What::Touch { write, call, path: path.clone(), symbol: None, lines } });
                }
                for symbol in symbols {
                    items.push(Item { key: (rev, 1, id), txn: Some(txn), ts, what: What::Touch { write, call, path: path.clone(), symbol: Some(symbol), lines } });
                }
            }
        } else {
            max_a = max_a.max(self.db.one::<i64>("SELECT COALESCE(MAX(id), -1) FROM access", [])?.unwrap_or(-1));
        }
        if self.o.wants_kind("warned") {
            // Notifications can be withdrawn (deleted), so their ids are not a high-water mark: by revision.
            let rows: Vec<(NotificationRow, i64)> = {
                let mut st = self.db.conn().prepare_cached("SELECT * FROM notification WHERE created_rev > ?1 AND created_rev <= ?2 ORDER BY created_rev, id")?;
                let v = st.query_map(params![lo, hi], |r| Ok((NotificationRow::from_row(r)?, r.get::<_, i64>("created_rev")?)))?.collect::<Result<_, _>>()?;
                v
            };
            for (n, rev) in rows {
                if NOTICES.contains(&n.kind.as_str()) {
                    continue;
                }
                let fields = self.warning(&n)?;
                items.push(Item { key: (rev, 2, n.id), txn: n.recipient_txn, ts: n.created_at, what: What::Event("warned", fields) });
            }
        }
        if self.o.wants_kind("peeked") {
            // Peeks are never deleted, but read by revision as the notifications are.
            let rows: Vec<Peek> = {
                let mut st = self.db.conn().prepare_cached("SELECT id, rev, txn_id, peer_txn, path, symbol, source, ts FROM peek WHERE rev > ?1 AND rev <= ?2 ORDER BY rev, id")?;
                let v = st
                    .query_map(params![lo, hi], |r| Ok(Peek { id: r.get(0)?, rev: r.get(1)?, txn: r.get(2)?, peer: r.get(3)?, path: r.get(4)?, symbol: r.get(5)?, source: r.get(6)?, ts: r.get(7)? }))?
                    .collect::<Result<_, _>>()?;
                v
            };
            for p in rows {
                let peer_task = self.work(p.peer)?.and_then(|w| w.get("task").cloned()).unwrap_or(Value::Null);
                // A look with `mascc diff` ('peek'), a read of their version ('read'), or a warning that showed it.
                let via = match p.source.as_str() {
                    "command" => "peek",
                    "read" => "read",
                    _ => "warning",
                };
                let fields = obj(json!({ "peer": p.peer, "peerTask": peer_task, "path": p.path, "symbol": p.symbol, "via": via }));
                items.push(Item { key: (p.rev, 4, p.id), txn: Some(p.txn), ts: p.ts, what: What::Event("peeked", fields) });
            }
        }
        if self.o.wants_kind("policy") {
            let mut st = self.db.conn().prepare_cached("SELECT id, rev, ts, detail_json FROM lifecycle WHERE event = ?1 AND session_id IS NULL AND rev > ?2 AND rev <= ?3 ORDER BY rev, id")?;
            let rows = st.query_map(params![mascc_stig_check::policy_watch::EVENT, lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))?;
            for r in rows {
                let (id, rev, ts, d) = r?;
                let mut fields = obj(detail(d));
                // The history's own keys stay in the store.
                fields.remove("prior");
                fields.remove("state");
                items.push(Item { key: (rev, 3, id), txn: None, ts, what: What::Event("policy", fields) });
            }
        }
        if self.o.wants_kind("state") {
            let mut st = self.db.conn().prepare_cached("SELECT id, rev, ts, detail_json FROM lifecycle WHERE event = ?1 AND session_id IS NULL AND rev > ?2 AND rev <= ?3 ORDER BY rev, id")?;
            let rows = st.query_map(params![BRANCH_STATE, lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))?;
            for r in rows {
                let (id, rev, ts, d) = r?;
                items.push(Item { key: (rev, 3, id), txn: None, ts, what: What::Event("state", obj(json!({ "state": detail(d) }))) });
            }
        }
        if self.o.wants_kind("target-moved") {
            let mut st = self.db.conn().prepare_cached("SELECT id, rev, ts, detail_json FROM lifecycle WHERE event = ?1 AND session_id IS NULL AND rev > ?2 AND rev <= ?3 ORDER BY rev, id")?;
            let rows = st.query_map(params![TARGET_MOVED, lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))?;
            for r in rows {
                let (id, rev, ts, d) = r?;
                items.push(Item { key: (rev, 3, id), txn: None, ts, what: What::Event("target-moved", obj(detail(d))) });
            }
        }
        if self.high.is_none() {
            // The first reading: everything at or below `hi` was looked at (a replay reads by revision).
            max_e = max_e.max(self.db.one::<i64>("SELECT COALESCE(MAX(id), -1) FROM txn_event", [])?.unwrap_or(-1));
            max_a = max_a.max(self.db.one::<i64>("SELECT COALESCE(MAX(id), -1) FROM access", [])?.unwrap_or(-1));
        }
        self.high = Some((max_e, max_a));
        items.sort_by_key(|i| i.key);
        Ok(items)
    }

    /// The event a `txn_event` row is, if any.
    fn txn_event(&self, id: i64, txn: i64, kind: &str, d: &Value) -> StoreResult<Option<(&'static str, Map<String, Value>)>> {
        let s = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
        let out = match kind {
            "begin" => Some(("begun", obj(json!({ "base": s("base_commit") })))),
            "abort" => Some(("ended", obj(json!({ "status": "aborted", "reason": s("reason") })))),
            "commit" => Some(("ended", obj(json!({ "status": "landed", "target": s("target"), "commit": d.get("landed").or_else(|| d.get("target_tip")).cloned().unwrap_or(Value::Null) })))),
            "refresh" => Some(("synced", obj(json!({ "head": s("head"), "origin": s("origin"), "detail": d })))),
            "prepare" => Some(("ready", obj(json!({ "prepared": true, "target": s("target") })))),
            "unprepare" => Some(("invalidated", obj(json!({ "reason": s("reason") })))),
            "ready" => {
                let before = self.previous_probe(txn, id)?;
                let (now, was) = (probe_ready(d), before.as_ref().is_some_and(probe_ready));
                match (now, was) {
                    (true, false) => Some(("ready", obj(json!({ "prepared": false, "target": s("target") })))),
                    (false, true) => Some(("invalidated", obj(json!({ "reason": s("reason"), "result": s("result") })))),
                    _ => None,
                }
            }
            "landing" => Some(("landing", obj(json!({ "target": s("target"), "auto": d.get("auto").and_then(Value::as_bool).unwrap_or(false), "by": s("by") })))),
            "state" => Some(("state", obj(json!({ "state": d })))),
            "outcome" => {
                let kind = match d.get("result").and_then(Value::as_str) {
                    Some("landed" | "partial") => "landed",
                    Some("rejected") => "rejected",
                    Some("deferred") => "deferred",
                    _ => return Ok(None),
                };
                let mut m = obj(d.clone());
                if !m.contains_key("files") {
                    m.insert("files".into(), json!([]));
                }
                Some((kind, m))
            }
            _ => None,
        };
        Ok(out)
    }

    /// The symbols (their qualified names) of the file version `blob` that lines `l` touch: "when known" (a parser
    /// reads the file, and its version is in git or still in the workspace).
    fn symbols_at(&mut self, blob: &str, workspace: Option<&str>, path: &str, l: (i64, i64)) -> Vec<String> {
        let Some(lang) = mascc_stig_lang::parse::lang_for(path) else { return vec![] };
        if !self.symbols.contains_key(blob) {
            let mut text = mascc_stig_git::batch::blob(self.ctx.cwd(), blob);
            if text.is_none() {
                // Not in git (an uncommitted version): the workspace's file, if it is still that version.
                let locator: Option<String> = workspace.and_then(|w| self.db.one::<String>("SELECT locator FROM workspace WHERE id = ?", [w]).ok().flatten());
                text = locator.and_then(|root| std::fs::read(std::path::Path::new(&root).join(path)).ok()).filter(|b| mascc_stig_core::home::blob_oid(b) == blob).and_then(|b| String::from_utf8(b).ok());
            }
            let syms = text.map(|t| mascc_stig_lang::symbols::extract_symbols(&t, lang)).unwrap_or_default();
            if self.symbols.len() > 256 {
                self.symbols.clear();
            }
            self.symbols.insert(blob.to_string(), syms);
        }
        let syms = &self.symbols[blob];
        let r = [l.0.max(1) as usize, l.1.max(1) as usize];
        mascc_stig_lang::symbols::symbols_touching(syms, r).into_iter().map(|t| t.symbol.qualname.clone()).collect()
    }

    /// The detail of the readiness probe of `txn` before the row `id`.
    fn previous_probe(&self, txn: i64, id: i64) -> StoreResult<Option<Value>> {
        let d: Option<Option<String>> = self
            .db
            .conn()
            .query_row("SELECT detail_json FROM txn_event WHERE txn_id = ?1 AND kind IN ('ready', 'auto') AND id < ?2 ORDER BY id DESC LIMIT 1", params![txn, id], |r| r.get(0))
            .optional()?;
        Ok(d.map(detail))
    }

    /// Has `txn` a landing outcome (landed) before the row `id`?
    fn has_outcome(&self, txn: i64, id: i64) -> StoreResult<bool> {
        Ok(self
            .db
            .one::<i64>(
                "SELECT 1 FROM txn_event WHERE txn_id = ?1 AND kind = 'outcome' AND id < ?2 AND json_extract(detail_json, '$.result') IN ('landed', 'partial') LIMIT 1",
                params![txn, id],
            )?
            .is_some())
    }

    /// A warning's fields: the finding (its JSON, as the store keeps it), its sentence and its envelope.
    fn warning(&mut self, n: &NotificationRow) -> StoreResult<Map<String, Value>> {
        // The finding as the store keeps it (a landing check's); a live warning keeps its detail only: the finding is
        // that detail with the warning's kind, severity, path and text.
        let mut finding = n.detail_json.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).map(obj).unwrap_or_default();
        finding.remove("delivered");
        for (k, v) in [("kind", json!(n.kind)), ("severity", json!(n.severity)), ("path", json!(n.path)), ("message", json!(n.message))] {
            finding.entry(k).or_insert(v);
        }
        let env = envelope::of(&self.db, Some(&self.ctx), n, &mut self.memo, mascc_stig_core::clock::now_ms())?.map(|e| e.to_json());
        Ok(obj(json!({
            "warning": {
                "id": n.id, "kind": n.kind, "severity": n.severity, "path": n.path, "sentence": first_sentence(&n.message),
                "session": n.recipient_session, "sourceTxn": n.source_txn, "finding": finding, "envelope": env,
            }
        })))
    }

    /// The work a transaction is: who (its session and agent), its owner, its workspace, its branch and its task.
    fn work(&mut self, txn: i64) -> StoreResult<Option<Map<String, Value>>> {
        if let Some(w) = self.works.get(&txn) {
            return Ok(Some(w.clone()));
        }
        let row: Option<(String, Option<String>, Option<String>)> = self
            .db
            .conn()
            .query_row("SELECT workspace_id, branch, task_key FROM txn WHERE id = ?", [txn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((ws, branch, task)) = row else { return Ok(None) };
        let session: Option<String> = self
            .db
            .one::<String>("SELECT session_id FROM call WHERE txn_id = ? AND session_id IS NOT NULL ORDER BY id LIMIT 1", [txn])?
            .or(self.db.one::<Option<String>>("SELECT owner FROM workspace WHERE id = ?", [&ws])?.flatten());
        let agent: Option<String> = match &session {
            Some(s) => self.db.one::<Option<String>>("SELECT COALESCE(label, agent_kind) FROM session WHERE id = ?", [s])?.flatten(),
            None => None,
        };
        let (name, locator): (Option<String>, Option<String>) =
            self.db.conn().query_row("SELECT name, locator FROM workspace WHERE id = ?", [&ws], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or((None, None));
        let owner = privacy::user_of_workspace(&self.db, &ws)?;
        let label = name.or_else(|| locator.as_deref().and_then(|l| std::path::Path::new(l).file_name()).map(|n| n.to_string_lossy().into_owned()));
        let w = obj(json!({
            "txn": txn, "session": session, "agent": agent, "owner": owner, "workspace": ws, "workspaceName": label, "branch": branch, "task": task,
        }));
        // Known in full once its session is: cached from then on.
        if session.is_some() {
            self.works.insert(txn, w.clone());
        }
        Ok(Some(w))
    }

    /// Do the work filters keep an event of this work?
    fn wanted(&self, work: Option<&Map<String, Value>>) -> bool {
        let o = &self.o;
        if o.txn.is_none() && o.task.is_none() && o.owner.is_none() && o.workspace.is_none() {
            return true;
        }
        let Some(w) = work else { return false };
        let s = |k: &str| w.get(k).and_then(Value::as_str);
        o.txn.is_none_or(|t| w.get("txn").and_then(Value::as_i64) == Some(t))
            && o.task.as_deref().is_none_or(|t| s("task") == Some(t))
            && o.owner.as_deref().is_none_or(|u| s("owner") == Some(u))
            && o.workspace.as_deref().is_none_or(|x| s("workspace") == Some(x) || s("workspaceName") == Some(x))
    }

    /// May the subscriber see this event (`signals.events`)?
    fn may_see(&self, sight: &Sight, kind: &str, txn: Option<i64>, work: Option<&Map<String, Value>>) -> StoreResult<bool> {
        if sight.events_all || sight.observer || PUBLIC_KINDS.contains(&kind) {
            return Ok(true);
        }
        if work.and_then(|w| w.get("owner")).and_then(Value::as_str) == Some(self.o.reader.as_str()) {
            return Ok(true);
        }
        // Landed work is on the target: never private.
        let Some(t) = txn else { return Ok(false) };
        Ok(self.db.one::<String>("SELECT status FROM txn WHERE id = ?", [t])?.as_deref() == Some("committed"))
    }

    /// A warning about another user's open work, as `warn.other_users` lets the subscriber see it: whole, without its
    /// code, or not at all (false).
    fn screen_warning(&self, sight: &Sight, fields: &mut Map<String, Value>) -> StoreResult<bool> {
        if sight.other_users == privacy::Sight::All {
            return Ok(true);
        }
        let source = fields.get("warning").and_then(|w| w.get("sourceTxn")).and_then(Value::as_i64);
        if !privacy::private_to_another(&self.db, source, &self.o.reader)? {
            return Ok(true);
        }
        if sight.other_users == privacy::Sight::Nothing {
            return Ok(false);
        }
        if let Some(Value::Object(w)) = fields.get_mut("warning") {
            let sentence = w.get("sentence").and_then(Value::as_str).unwrap_or("").to_string();
            w.insert("sentence".into(), json!(privacy::names_only(&sentence)));
            if let Some(Value::Object(f)) = w.get_mut("finding") {
                for k in ["shown", "diff", "hunks", "message"] {
                    f.remove(k);
                }
            }
        }
        Ok(true)
    }
}

/// Coalesce the touches into read and wrote events; every event with the work it belongs to, its revision and
/// its time, in order.
fn coalesce(items: Vec<Item>, symbols: bool, window: i64) -> Vec<Raw> {
    let window = window.max(0);
    let mut out: Vec<Keyed> = vec![];
    let mut open: Vec<Group> = vec![];
    let close = |g: Group, out: &mut Vec<Keyed>| {
        let kind = if g.write { "wrote" } else { "read" };
        let (txn, key, ts, m) = g.into_event(symbols);
        out.push((key, Some(txn), ts, kind, m));
    };
    for it in items {
        match it.what {
            What::Touch { write, call, path, symbol, lines } => {
                let txn = it.txn.unwrap_or(-1);
                // A group that has lasted the window closes before this touch joins one; with no window, a group is
                // one call's.
                let full = |g: &Group| if window > 0 { it.ts - g.first_ts > window } else { g.last_call != call };
                if let Some(i) = open.iter().position(|g| g.txn == txn && g.write == write && full(g)) {
                    let g = open.remove(i);
                    close(g, &mut out);
                }
                match open.iter_mut().find(|g| g.txn == txn && g.write == write) {
                    Some(g) => g.add(it.key, it.ts, call, path, symbol, lines),
                    None => {
                        let mut g = Group { write, txn, first_key: it.key, last_key: it.key, first_ts: it.ts, last_ts: it.ts, calls: BTreeSet::new(), last_call: call, files: vec![] };
                        g.add(it.key, it.ts, call, path, symbol, lines);
                        open.push(g);
                    }
                }
            }
            What::Event(kind, fields) => {
                // Something else happened to the work: what it read and wrote until now comes first.
                if let Some(t) = it.txn {
                    let (mine, rest): (Vec<Group>, Vec<Group>) = std::mem::take(&mut open).into_iter().partition(|g| g.txn == t);
                    open = rest;
                    for g in mine {
                        close(g, &mut out);
                    }
                }
                out.push((it.key, it.txn, it.ts, kind, fields));
            }
        }
    }
    for g in open {
        close(g, &mut out);
    }
    out.sort_by_key(|e| e.0);
    out.into_iter().map(|(key, txn, ts, kind, m)| (txn, key.0, ts, kind, m)).collect()
}

/// The store's revision.
pub fn revision(db: &SqliteStore) -> StoreResult<i64> {
    Ok(db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0))
}

/// The gap event: the reader was left behind; subscribe again from `resume_from` (every event up to it was sent).
pub fn gap(resume_from: i64, reason: &str) -> Value {
    json!({ "kind": "gap", "revision": resume_from, "resumeFrom": resume_from, "ts": mascc_stig_core::clock::now_ms(), "reason": reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ranges_merge() {
        assert_eq!(merge(vec![(10, 20), (1, 5), (6, 8), (19, 30), (40, 41)]), vec![(1, 8), (10, 30), (40, 41)]);
        assert_eq!(merge(vec![]), vec![]);
    }

    fn touch(rev: i64, id: i64, txn: i64, ts: i64, write: bool, path: &str, lines: Option<(i64, i64)>) -> Item {
        Item { key: (rev, 1, id), txn: Some(txn), ts, what: What::Touch { write, call: id, path: path.into(), symbol: Some(format!("f{id}")), lines } }
    }

    fn event(rev: i64, id: i64, txn: i64, kind: &'static str) -> Item {
        Item { key: (rev, 0, id), txn: Some(txn), ts: 0, what: What::Event(kind, Map::new()) }
    }

    type Out = (Option<i64>, i64, &'static str, Map<String, Value>);

    fn coalesce_all(items: Vec<Item>) -> Vec<Out> {
        coalesce(items, true, 1000).into_iter().map(|(t, rev, _, k, m)| (t, rev, k, m)).collect()
    }

    #[test]
    fn a_burst_of_touches_is_one_event_per_work_and_kind_until_something_else_happens() {
        let items = vec![
            event(1, 1, 7, "begun"),
            touch(2, 10, 7, 100, false, "a.py", Some((1, 10))),
            touch(3, 11, 8, 110, false, "b.py", None),
            touch(4, 12, 7, 120, false, "a.py", Some((11, 20))),
            touch(4, 13, 7, 120, true, "a.py", Some((5, 5))),
            touch(5, 14, 7, 130, false, "c.py", None),
            event(6, 2, 7, "synced"),
            touch(7, 15, 7, 140, false, "a.py", Some((1, 2))),
        ];
        let out = coalesce_all(items);
        let kinds: Vec<(Option<i64>, i64, &str)> = out.iter().map(|e| (e.0, e.1, e.2)).collect();
        assert_eq!(kinds, [(Some(7), 1, "begun"), (Some(8), 3, "read"), (Some(7), 4, "wrote"), (Some(7), 5, "read"), (Some(7), 6, "synced"), (Some(7), 7, "read")]);
        let read = &out[3].3;
        assert_eq!(read["files"], json!([{"path": "a.py", "lines": [[1, 20]], "symbols": ["f10", "f12"]}, {"path": "c.py", "lines": null, "symbols": ["f14"]}]));
        assert_eq!((read["calls"].clone(), read["fromRevision"].clone()), (json!(3), json!(2)));
    }

    #[test]
    fn also_adds_to_the_default_kinds_whatever_they_are() {
        let defaults = Options::default();
        let more = Options { also: vec!["peeked".into()], ..Options::default() };
        // Every kind the default stream carries, and peeked: derived from KINDS, so a default kind added later is in.
        for k in KINDS {
            assert_eq!(more.wants_kind(k), defaults.wants_kind(k) || *k == "peeked", "{k}");
        }
        assert!(!defaults.carried().contains(&"peeked".to_string()));
        assert_eq!(more.carried().len(), defaults.carried().len() + 1);
        // With `kinds`: those and these.
        let named = Options { kinds: Some(vec!["landed".into()]), also: vec!["state".into()], ..Options::default() };
        assert_eq!(named.carried(), ["landed", "state"]);
        // Attention off: no read or wrote, whatever is asked.
        let off = Options { attention: Attention::Off, also: vec!["read".into()], ..Options::default() };
        assert!(!off.carried().iter().any(|k| k == "read" || k == "wrote"));
    }
}
