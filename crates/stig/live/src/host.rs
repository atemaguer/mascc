//! Warnings as data, for a host that consumes the hook's answer itself (`MASCC_ANSWER=full`, spec/hooks.md "The
//! answer for a host") and for `mascc prepare --json`'s `warnings`: one object per warning
//! (spec/schemas/warning.json), with a stable id, the host's severity (`conflict` or `awareness`, separate from
//! mascc's own severity and tier), a plain-words label of its kind, where it is, and who the other work is.
//!
//! The objects carry no prose for a person beyond the warning's own text: a host composes what it shows.

use mascc_stig_core::{Finding, NotificationRow, TxnRow};
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

use crate::txn::Warning;

/// `MASCC_ANSWER`: `full` adds the warnings as data to the hook's answer.
pub const ENV_ANSWER: &str = "MASCC_ANSWER";

/// Is `MASCC_ANSWER=full` set in this process's environment?
pub fn full_answer() -> bool {
    mascc_stig_core::env::env_var(ENV_ANSWER).is_some_and(|v| v.trim() == "full")
}

/// A plain-words label of a warning's kind (a finding id, or a notice that is not one).
pub fn label(kind: &str) -> &'static str {
    match kind {
        "ww" => "changed the same code",
        "stale_read" => "read before it changed",
        "write_skew" => "changed code the other relies on",
        "read_version_mismatch" => "read an older version",
        "phantom" => "searched before new code appeared",
        "dirty_read" => "relied on unfinished work",
        "isolation_violation" => "worked in another's checkout",
        "opaque" => "could not be checked",
        "duplicate" => "wrote the same thing twice",
        "branch" => "changed on another branch",
        "refresh" => "brought in the target",
        "checkpoint" => "saved a checkpoint",
        "landing" => "a landing's result",
        "subscription" => "a watched change",
        "arrival" => "others working here",
        _ => "a notice",
    }
}

/// The host's severity: `conflict` for a landed change over lines this work changed, or a landing check that would
/// reject the work as it is (whoever made the change), and, with another work known, the same lines (or definition)
/// changed by both, a read that went stale because the other work landed, or a changed name a line of this work uses;
/// else `awareness`. Biased toward awareness: a false `conflict` costs a turn on both sides, and wakes an idle session.
/// A read of lines another work changed but has not landed is awareness: the reader's files don't have the change, and
/// when both works changed those lines, their `ww` is the one conflict of the clash. `class` is the tier class
/// (spec/policy.md "Signals").
pub fn host_severity(kind: &str, class: &str, d: &Value, other_state: Option<&str>, other_known: bool) -> &'static str {
    let conflict = match class {
        "landed_over" | "cannot_land" => true,
        _ if !other_known => false,
        "uses" => true,
        "ww" => same_place(d),
        _ => kind == "stale_read" && other_state == Some("landed"),
    };
    if conflict {
        "conflict"
    } else {
        "awareness"
    }
}

/// Is the warning about the same place in both works: the same symbol, or overlapping lines?
fn same_place(d: &Value) -> bool {
    if d.get("precision").and_then(Value::as_str) == Some("symbol") {
        return true;
    }
    match (range(d.get("mine").or_else(|| d.get("lines"))), range(d.get("theirs").or_else(|| d.get("otherLines")))) {
        (Some((a, b)), Some((c, e))) => a <= e && c <= b,
        _ => false,
    }
}

/// A `[start, end]` range.
pub fn range(v: Option<&Value>) -> Option<(i64, i64)> {
    let a = v?.as_array()?;
    Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?))
}

/// The stable id of a warning: `w-` and 16 hex digits of the SHA-1 of this work, the other work, the kind, the path
/// and the place (the symbol when known, else the lines). The same conflict told again has the same id; another
/// place, another kind or another pair of works has another.
pub fn warning_id(this: &str, other: &str, kind: &str, path: &str, place: &str) -> String {
    let key = format!("{this}\n{other}\n{kind}\n{path}\n{place}");
    format!("w-{}", &mascc_stig_core::home::sha1_hex(key.as_bytes())[..16])
}

/// How a work is keyed in an id: its task key, else its global id `<host>:<id>` (spec/distributed.md), the same on
/// every host whose store has the work.
fn work_key(t: &TxnRow) -> String {
    t.task_key_or_global_id()
}

/// The other work of a warning, as a host names it: `{task, agent, title, for, state, paused, host, work}` (`work`: its global id,
/// `host`: the host that continues it; spec/distributed.md §2).
pub struct Other {
    pub key: String,
    pub json: Value,
    pub state: Option<&'static str>,
}

/// The labels an attach gave a workspace (`{"agent", "title", "for"}`, kept after the attachment closed).
pub fn attached_labels(db: &SqliteStore, ws_id: &str) -> StoreResult<Value> {
    Ok(db.get_meta(&mascc_stig_git::attached::labels_key(ws_id))?.and_then(|j| serde_json::from_str::<Value>(&j).ok()).filter(Value::is_object).unwrap_or_else(|| json!({})))
}

/// A work's state for a host: `uncommitted`, `committed` (by the envelope, when known), `prepared`, `landed` or
/// `abandoned`.
pub fn state_of(db: &SqliteStore, t: &TxnRow, seen: Option<&str>) -> StoreResult<&'static str> {
    Ok(match t.status.as_str() {
        "committed" => "landed",
        "aborted" => "abandoned",
        _ if mascc_stig_store::lease::prepared_state(db, t.id)?.is_some() => "prepared",
        _ => match seen {
            Some("committed") => "committed",
            Some("landed") => "landed",
            _ => "uncommitted",
        },
    })
}

/// The other work `txn` (with the session whose call it was, for its agent's label).
pub fn other_of(db: &SqliteStore, txn: i64, session: Option<&str>, seen: Option<&str>) -> StoreResult<Option<Other>> {
    let Some(t) = db.get_txn(txn)? else { return Ok(None) };
    let labels = attached_labels(db, &t.workspace.id)?;
    let s = |k: &str| labels.get(k).and_then(Value::as_str).map(str::to_string);
    let agent = match session {
        Some(sid) => crate::own::label_of(db, sid)?,
        None => None,
    }
    .or_else(|| s("agent"))
    .or(sessions_label(db, t.id)?);
    let state = state_of(db, &t, seen)?;
    // Held by its host (spec/store.md §5.2 "Held"): `{reason, since, until}`, else null.
    let paused = match t.status.as_str() {
        "open" => mascc_stig_store::lease::held(db, t.id, mascc_stig_core::clock::now_ms())?.map(|h| h.to_json()),
        _ => None,
    };
    Ok(Some(Other {
        key: work_key(&t),
        json: json!({ "task": t.task_key, "agent": agent, "title": s("title"), "for": s("for"), "state": state, "paused": paused, "host": host_of(&t), "work": t.global_id() }),
        state: Some(state),
    }))
}

/// The host that continues a work now (spec/distributed.md §2 "A work's current host"): this store's for its own works,
/// another host's for one learnt from that host's log; None for a released work no host continues.
pub fn host_of(t: &TxnRow) -> Option<String> {
    match t.current() {
        Some("") => None,
        Some(h) => Some(h.to_string()),
        None => Some(mascc_stig_core::workspace::this_machine().to_string()),
    }
}

/// The label of the newest labelled session of a work.
pub fn sessions_label(db: &SqliteStore, txn: i64) -> StoreResult<Option<String>> {
    db.one::<Option<String>>(
        "SELECT COALESCE(s.label, ps.label) FROM call c JOIN session s ON s.id = c.session_id LEFT JOIN session ps ON ps.id = s.parent_id
          WHERE c.txn_id = ? AND COALESCE(s.label, ps.label) IS NOT NULL ORDER BY c.id DESC LIMIT 1",
        [txn],
    )
    .map(Option::flatten)
}

/// The warning as the agent reads it alone, without its bullet and severity: its text, envelope and hunks.
fn agent_text(w: &Warning) -> String {
    let mut n = w.notice();
    n.kind = None;
    let line = crate::live::notice_line(&n);
    let prefix = if w.plain { "- ".to_string() } else { format!("- [{}] ", w.severity) };
    line.strip_prefix(&prefix).map(str::to_string).unwrap_or(line)
}

/// One delivered warning as data: `n` the queued row, `w` the warning made of it at delivery, `class` its tier class.
pub fn of_delivered(db: &SqliteStore, n: &NotificationRow, w: &Warning, class: &str) -> StoreResult<Value> {
    let d: Value = n.detail_json.as_deref().and_then(|d| serde_json::from_str(d).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let this = match n.recipient_txn {
        Some(t) => db.get_txn(t)?.map(|t| work_key(&t)),
        None => None,
    }
    .unwrap_or_else(|| format!("session:{}", n.recipient_session));
    let seen = w.envelope.as_ref().and_then(|e| e.state);
    let other = match n.source_txn.filter(|s| Some(*s) != n.recipient_txn) {
        Some(t) => other_of(db, t, n.source_session.as_deref(), seen)?,
        None => None,
    };
    let symbol = w.symbol.clone().or_else(|| first_symbol(&d));
    let lines = range(d.get("mine"))
        .or_else(|| range(d.get("lines")))
        .or_else(|| range(w.read.as_ref().and_then(|r| r.get("lines"))))
        .or_else(|| w.envelope.as_ref().and_then(|e| e.why_you.iter().find(|t| Some(&t.path) == w.path.as_ref()).and_then(|t| t.lines)));
    let other_state = other.as_ref().and_then(|o| o.state);
    let other_key = other.as_ref().map(|o| o.key.clone()).or_else(|| commit_key(&d)).unwrap_or_default();
    // The tier class it was delivered in; where delivery had none (tiers off), the class of the warning itself.
    let class = if class.is_empty() { crate::tiers::class_of(n, &crate::tiers::Facts { lands: true, ..Default::default() }) } else { class };
    let mut o = object(&Parts {
        this: &this,
        other_key: &other_key,
        kind: &n.kind,
        class,
        detail: &d,
        path: n.path.as_deref(),
        lines,
        symbol: symbol.as_deref(),
        rank: &n.severity,
        delivery: Some(&w.delivery),
        other: other.as_ref().map(|o| &o.json),
        other_state,
        text: &agent_text(w),
    });
    // An arrival note (crate::arrival): its area, the files it names, and the other works.
    if let (true, Value::Object(m)) = (n.kind == crate::arrival::KIND, &mut o) {
        m.insert("arrival".into(), json!({ "area": d.get("area"), "paths": d.get("paths").cloned().unwrap_or_else(|| json!([])), "others": d.get("others").cloned().unwrap_or_else(|| json!([])) }));
    }
    Ok(o)
}

/// The other side of a warning without another work (commits of the target): its first commit.
fn commit_key(d: &Value) -> Option<String> {
    let c = d.get("other").and_then(|o| o.get("commits")).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).or_else(|| d.get("commit").and_then(Value::as_str))?;
    Some(format!("commit:{c}"))
}

/// The first symbol a finding names (`<name> (<facet>)`), without its facet.
fn first_symbol(d: &Value) -> Option<String> {
    let s = d.get("symbols").and_then(Value::as_array)?.first()?.as_str()?;
    Some(s.split(" (").next().unwrap_or(s).to_string())
}

/// A finding of a landing check (`mascc prepare --json`) of the work `txn` as data: the object its warning has
/// when the check queues it, with the same id and the same host severity.
pub fn of_finding(db: &SqliteStore, txn: &TxnRow, f: &Finding) -> StoreResult<Value> {
    let d = f.to_json();
    let other = match f.other.as_ref().and_then(|o| o.txn_id).filter(|t| *t != txn.id) {
        Some(t) => other_of(db, t, f.other.as_ref().and_then(|o| o.session_id.as_deref()), None)?,
        None => None,
    };
    // Its tier class, as the queued warning's.
    let row = NotificationRow {
        id: 0,
        recipient_session: String::new(),
        recipient_txn: Some(txn.id),
        source_session: None,
        source_txn: f.other.as_ref().and_then(|o| o.txn_id),
        source_call: None,
        kind: f.kind.clone(),
        severity: f.severity.as_str().to_string(),
        path: f.path.clone(),
        message: f.message.clone(),
        detail_json: Some(mascc_stig_core::json::stringify(&d)),
        dedupe_key: String::new(),
        coalesce_key: None,
        created_at: 0,
        delivered_at: None,
        delivered_call: None,
        created_rev: None,
        delivered_rev: None,
        hook_ms: None,
    };
    let class = crate::tiers::class_of(&row, &crate::tiers::Facts { lands: true, ..Default::default() });
    let symbol = first_symbol(&d);
    let other_state = other.as_ref().and_then(|o| o.state);
    let other_key = other.as_ref().map(|o| o.key.clone()).or_else(|| commit_key(&d)).unwrap_or_default();
    Ok(object(&Parts {
        this: &work_key(txn),
        other_key: &other_key,
        kind: &f.kind,
        class,
        detail: &d,
        path: f.path.as_deref(),
        lines: f.lines,
        symbol: symbol.as_deref(),
        rank: f.severity.as_str(),
        delivery: None,
        other: other.as_ref().map(|o| &o.json),
        other_state,
        text: &f.message,
    }))
}

/// What a warning object is made of.
pub struct Parts<'a> {
    pub this: &'a str,
    pub other_key: &'a str,
    pub kind: &'a str,
    pub class: &'a str,
    pub detail: &'a Value,
    pub path: Option<&'a str>,
    pub lines: Option<(i64, i64)>,
    pub symbol: Option<&'a str>,
    pub rank: &'a str,
    pub delivery: Option<&'a str>,
    pub other: Option<&'a Value>,
    pub other_state: Option<&'a str>,
    pub text: &'a str,
}

/// The warning object (spec/schemas/warning.json).
pub fn object(p: &Parts) -> Value {
    let place = match (p.symbol, p.lines) {
        (Some(s), _) => s.to_string(),
        (None, Some((a, b))) => format!("{a}-{b}"),
        (None, None) => String::new(),
    };
    let mut o = Map::new();
    o.insert("id".into(), json!(warning_id(p.this, p.other_key, p.kind, p.path.unwrap_or(""), &place)));
    o.insert("severity".into(), json!(host_severity(p.kind, p.class, p.detail, p.other_state, p.other.is_some())));
    o.insert("kind".into(), json!(p.kind));
    o.insert("label".into(), json!(label(p.kind)));
    o.insert("rank".into(), json!(p.rank));
    o.insert("tier".into(), json!(p.class));
    if let Some(d) = p.delivery.filter(|d| !d.is_empty()) {
        o.insert("delivery".into(), json!(d));
    }
    o.insert("path".into(), json!(p.path));
    o.insert("lines".into(), p.lines.map(|(a, b)| json!([a, b])).unwrap_or(Value::Null));
    if let Some(s) = p.symbol {
        o.insert("symbol".into(), json!(s));
    }
    o.insert("other".into(), p.other.cloned().unwrap_or(Value::Null));
    o.insert("text".into(), json!(p.text));
    Value::Object(o)
}

/// The feed of queued warnings (`mascc findings`, spec/cli.md `findings`): what a host reads between turns, from
/// outside any hook. Reading it changes nothing: a warning stays queued until a hook of the work delivers it.
///
/// Its cursor is the store's revision ([`revision`]): every warning queued (or queued again with what it says now)
/// takes a revision, every delivery too, so "after the cursor" is a revision range, and the same in every process.
pub mod feed {
    use super::*;
    use mascc_stig_core::Policy;
    use mascc_stig_store::rusqlite::{params, OptionalExtension};
    use mascc_stig_store::FromRow;
    use mascc_stig_check::RepoContext;
    use std::collections::{BTreeMap, HashSet};

    /// The prefix of a cursor: a cursor is opaque to a host, and the prefix lets mascc change what follows it.
    const PREFIX: &str = "r";

    /// The store's revision now: what a feed read now has seen.
    pub fn revision(db: &SqliteStore) -> StoreResult<i64> {
        Ok(db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0))
    }

    /// A cursor for the revision `rev`.
    pub fn cursor(rev: i64) -> String {
        format!("{PREFIX}{rev}")
    }

    /// The revision of a cursor; None: not a cursor of mascc's.
    pub fn parse_cursor(c: &str) -> Option<i64> {
        c.trim().strip_prefix(PREFIX)?.parse::<i64>().ok().filter(|r| *r >= 0)
    }

    /// What the feed says of one work.
    #[derive(Debug, Default)]
    pub struct WorkFeed {
        /// The warnings queued for it (after the cursor: queued or queued again since), as warning objects with their
        /// `delivery` (`interrupt` or `digest`: when its hook tells the agent).
        pub warnings: Vec<Value>,
        /// Warnings that left its queue since the cursor: `{"id", "why": "delivered" | "withdrawn"}`.
        pub gone: Vec<Value>,
    }

    /// The SQL of a deliverable queued row (as the hook's delivery takes them: [`mascc_stig_store::Store::pending_notifications`]).
    const QUEUED: &str = "n.delivered_at IS NULL AND n.severity IN ('high', 'medium', 'low') AND (n.detail_json IS NULL OR json_extract(n.detail_json, '$.relevant') IS NOT 0)";

    /// The rows queued for the works `txns` that are new in the revisions `(since, upto]`, by work, oldest first: queued
    /// (or queued again, with what it says now) then, or about another work that ended then (it landed or was
    /// abandoned: the warning's `other.state`, and maybe its severity, changed).
    pub fn queued_rows(db: &SqliteStore, txns: &[i64], since: i64, upto: i64) -> StoreResult<BTreeMap<i64, Vec<NotificationRow>>> {
        let mut out: BTreeMap<i64, Vec<NotificationRow>> = BTreeMap::new();
        if txns.is_empty() {
            return Ok(out);
        }
        let ids = txns.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut st = db.conn().prepare(&format!(
            "SELECT n.* FROM notification n LEFT JOIN txn s ON s.id = n.source_txn WHERE n.recipient_txn IN ({ids}) AND {QUEUED}
               AND ((COALESCE(n.created_rev, 0) > ?1 AND COALESCE(n.created_rev, 0) <= ?2) OR (s.ended_rev > ?1 AND s.ended_rev <= ?2))
             ORDER BY n.id"
        ))?;
        for n in st.query_map(params![since, upto], NotificationRow::from_row)? {
            let n = n?;
            out.entry(n.recipient_txn.unwrap_or_default()).or_default().push(n);
        }
        Ok(out)
    }

    /// The rows of the works `txns` that left the queue in the revisions `(since, upto]` (delivered, or withdrawn:
    /// superseded before delivery), by work. None when there is no cursor (a first read has nothing that left).
    pub fn gone_rows(db: &SqliteStore, txns: &[i64], since: i64, upto: i64) -> StoreResult<BTreeMap<i64, Vec<NotificationRow>>> {
        let mut out: BTreeMap<i64, Vec<NotificationRow>> = BTreeMap::new();
        if txns.is_empty() || since == 0 {
            return Ok(out);
        }
        let ids = txns.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut st = db.conn().prepare(&format!(
            "SELECT n.* FROM notification n WHERE n.recipient_txn IN ({ids}) AND n.delivered_rev > ?1 AND n.delivered_rev <= ?2
               AND NOT EXISTS (SELECT 1 FROM notification q WHERE q.recipient_txn = n.recipient_txn AND q.delivered_at IS NULL
                                 AND q.kind = n.kind AND q.path IS n.path AND q.source_txn IS n.source_txn)
             ORDER BY n.id"
        ))?;
        for n in st.query_map(params![since, upto], NotificationRow::from_row)? {
            let n = n?;
            out.entry(n.recipient_txn.unwrap_or_default()).or_default().push(n);
        }
        Ok(out)
    }

    /// The feed of the work `t` from its rows: the warnings its hook would deliver (not the silent ones, which only
    /// stay recorded), one object per warning id (a work's sessions each have their row of a warning).
    pub fn of_work(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, t: &TxnRow, queued: Vec<NotificationRow>, gone: &[NotificationRow], now: i64) -> StoreResult<WorkFeed> {
        let mut f = WorkFeed::default();
        let mut memo = crate::envelope::Memo::default();
        let mut seen = HashSet::new();
        // The text its hook would give the work's agent: without the commands that reader can't or shouldn't run
        // (spec/hooks.md "Commands in agent-facing text"; an attached work's: none).
        let reader = crate::harness::Reader::decide(policy, t.workspace.kind == mascc_stig_core::workspace::ATTACHED);
        for mut n in crate::privacy::screen(db, ctx, &t.workspace.id, queued)? {
            let (task, agent) = crate::signals::recipient_of(db, &n)?;
            let (level, tier) = crate::signals::level_of(db, policy, &n, task.as_deref(), agent.as_deref())?;
            if level == "silent" {
                continue;
            }
            // About an idle work's change (spec/store.md §5.4): at most `low`, as its hook delivers it.
            if tier.class == "idle" && crate::live::sev_rank(&n.severity) > crate::live::sev_rank("low") {
                n.severity = "low".into();
            }
            let mut w = crate::txn::to_warning(db, Some(ctx), &n, &mut memo, now)?;
            w.delivery = level.to_string();
            w.tier = tier.effective().to_string();
            crate::txn::no_peek(&mut w, policy);
            let mut o = of_delivered(db, &n, &w, tier.class)?;
            if let Some(Value::String(t)) = o.get_mut("text") {
                *t = crate::harness::for_reader(t, reader);
            }
            if seen.insert(o["id"].as_str().unwrap_or_default().to_string()) {
                f.warnings.push(o);
            }
        }
        let mut seen = HashSet::new();
        for n in gone {
            let w = crate::txn::to_warning(db, Some(ctx), n, &mut memo, now)?;
            let o = of_delivered(db, n, &w, "")?;
            let id = o["id"].as_str().unwrap_or_default().to_string();
            let d: Value = n.detail_json.as_deref().and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null);
            let why = if d.get("superseded").is_some() { "withdrawn" } else { "delivered" };
            if seen.insert(id.clone()) {
                f.gone.push(json!({ "id": id, "why": why }));
            }
        }
        Ok(f)
    }

    /// The warnings other hosts' hooks delivered (spec/distributed.md §3: each `hook` entry's `shown`), as applied here
    /// in the revisions `(since, upto]`, oldest first: one object per delivery, `{host, session, at, work, task, other,
    /// kind, path, warning}`: the host and session that were told, when (the entry's time), the work told and the other
    /// work (global ids), and `warning`, the warning object (the same id as on every host) when this store has the
    /// warning (else null: its kind and path only).
    pub fn delivered_elsewhere(db: &SqliteStore, ctx: &RepoContext, since: i64, upto: i64, now: i64) -> StoreResult<Vec<Value>> {
        let me = mascc_stig_store::log::store_host(db)?;
        let rows: Vec<(String, i64, Option<i64>, String)> = {
            let mut st = db.conn().prepare(
                "SELECT host, ts, rev, body_json FROM event_log WHERE host <> ?1 AND kind = 'hook' AND COALESCE(rev, 0) > ?2 AND COALESCE(rev, 0) <= ?3
                   AND body_json LIKE '%\"shown\":[{%' ORDER BY rev, host, seq",
            )?;
            let v = st.query_map(params![me, since, upto], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        let mut memo = crate::envelope::Memo::default();
        let mut out = vec![];
        for (host, ts, rev, body) in rows {
            let b: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            for k in b.get("shown").and_then(Value::as_array).into_iter().flatten() {
                let s = |f: &str| k.get(f).and_then(Value::as_str).map(str::to_string);
                // The row this delivery marked delivered here (in the transaction that applied it), else any of its rows.
                let n: Option<NotificationRow> = db
                    .conn()
                    .query_row(
                        "SELECT n.* FROM notification n LEFT JOIN txn r ON r.id = n.recipient_txn LEFT JOIN txn s ON s.id = n.source_txn
                          WHERE n.recipient_session = ?1 AND n.kind = ?2 AND n.path IS ?3
                            AND (r.host || ':' || r.host_id) IS ?4 AND (s.host || ':' || s.host_id) IS ?5
                          ORDER BY (n.delivered_rev IS ?6) DESC, n.id LIMIT 1",
                        params![s("session"), s("kind"), s("path"), s("work"), s("other"), rev],
                        NotificationRow::from_row,
                    )
                    .optional()?;
                let warning = match &n {
                    Some(n) => {
                        let w = crate::txn::to_warning(db, Some(ctx), n, &mut memo, now)?;
                        of_delivered(db, n, &w, "")?
                    }
                    None => Value::Null,
                };
                let task: Option<String> = match s("work").as_deref().map(|w| mascc_stig_store::log::txn_of_global(db, w)).transpose()?.flatten() {
                    Some(t) => db.get_txn(t)?.and_then(|t| t.task_key),
                    None => None,
                };
                out.push(json!({
                    "host": host, "session": s("session"), "at": iso_ms(ts), "work": s("work"), "task": task, "other": s("other"),
                    "kind": s("kind"), "path": s("path"), "warning": warning,
                }));
            }
        }
        Ok(out)
    }

    fn iso_ms(ms: i64) -> String {
        mascc_stig_core::clock::iso(ms)
    }

    /// The work rows of `ids`.
    pub fn works(db: &SqliteStore, ids: &[i64]) -> StoreResult<Vec<TxnRow>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(t) = db.get_txn(*id)? {
                out.push(t);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_change_with_the_place() {
        let a = warning_id("t/1", "t/2", "ww", "a.py", "3-4");
        assert_eq!(a, warning_id("t/1", "t/2", "ww", "a.py", "3-4"));
        assert!(a.starts_with("w-") && a.len() == 18, "{a}");
        assert_ne!(a, warning_id("t/1", "t/2", "ww", "a.py", "3-5"));
        assert_ne!(a, warning_id("t/2", "t/1", "ww", "a.py", "3-4"));
        assert_ne!(a, warning_id("t/1", "t/2", "stale_read", "a.py", "3-4"));
    }

    #[test]
    fn severity_errs_toward_awareness() {
        let lines = json!({"mine": [3, 5], "theirs": [5, 9], "precision": "lines"});
        let apart = json!({"mine": [3, 5], "theirs": [6, 9], "precision": "lines"});
        let file = json!({"mine": null, "theirs": null, "precision": "file"});
        assert_eq!(host_severity("ww", "ww", &lines, Some("uncommitted"), true), "conflict");
        assert_eq!(host_severity("ww", "ww", &apart, Some("uncommitted"), true), "awareness");
        assert_eq!(host_severity("ww", "ww", &file, Some("uncommitted"), true), "awareness");
        assert_eq!(host_severity("ww", "ww", &lines, None, false), "awareness", "no other work to settle it with");
        assert_eq!(host_severity("ww", "landed_over", &lines, None, false), "conflict", "the target changed its lines");
        assert_eq!(host_severity("stale_read", "stale_read", &file, Some("uncommitted"), true), "awareness");
        assert_eq!(host_severity("stale_read", "stale_read", &file, Some("landed"), true), "conflict");
        assert_eq!(host_severity("stale_read", "stale_read", &lines, Some("uncommitted"), true), "awareness", "not landed: the ww is the conflict");
        assert_eq!(host_severity("stale_read", "stale_read", &lines, Some("committed"), true), "awareness");
        assert_eq!(host_severity("stale_read", "stale_read", &lines, Some("landed"), true), "conflict");
        assert_eq!(host_severity("stale_read", "uses", &file, Some("uncommitted"), true), "conflict");
        assert_eq!(host_severity("ww", "landed_over", &file, Some("landed"), true), "conflict");
        assert_eq!(host_severity("write_skew", "cannot_land", &file, Some("landed"), true), "conflict");
        assert_eq!(host_severity("write_skew", "breaks", &lines, Some("uncommitted"), true), "awareness");
        assert_eq!(host_severity("duplicate", "duplicate_same_file", &file, Some("uncommitted"), true), "awareness");
        assert_eq!(host_severity("isolation_violation", "shared_checkout", &file, Some("uncommitted"), true), "awareness");
        assert_eq!(host_severity("stale_read", "moot", &file, Some("landed"), true), "conflict");
    }

    #[test]
    fn a_cursor_reads_back_and_rejects_what_is_not_one() {
        assert_eq!(feed::parse_cursor(&feed::cursor(42)), Some(42));
        assert_eq!(feed::parse_cursor(" r0 "), Some(0));
        for bad in ["", "42", "r", "r-1", "rx", "w-1"] {
            assert_eq!(feed::parse_cursor(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_finding_kind_has_a_label() {
        for k in ["ww", "stale_read", "write_skew", "phantom", "dirty_read", "read_version_mismatch", "isolation_violation", "opaque", "duplicate"] {
            assert_ne!(label(k), "a notice", "{k}");
        }
        assert_eq!(label("stale_read"), "read before it changed");
    }
}
