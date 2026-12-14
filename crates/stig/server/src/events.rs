//! The events a `watch` streams (spec/daemon.md "Watch"), read from the store: every row that carries a revision and
//! says something happened to a transaction (`txn_event`), a warning queued for a session (`notification`), or a
//! lease of the server (`lifecycle` rows `lease_grant`, `lease_revoke`, `lease_expired`). The store is the one source:
//! hooks and commands that run without the server write the same rows, so a watch sees their events too, in revision
//! order. The server keeps the newest `history` events in memory; a watch from an older revision is `compacted`.

use mascc_stig_store::{SqliteStore, StoreResult};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;

/// The `lifecycle` events of the server's leases.
pub const LEASE_EVENTS: &[&str] = &["lease_grant", "lease_revoke", "lease_expired"];

/// One event: its revision, its kind (`event`), its transaction (for the `txns` filter), and its JSON (without the
/// `watch` field, which each watch adds).
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub rev: i64,
    pub kind: String,
    pub txn: Option<i64>,
    pub body: Map<String, Value>,
}

/// The kind of event a `txn_event` row is (but `state`, a work's state, which only the event stream carries: `Events`): a landing (`commit`) is `land`, a sync or a skipped one (`refresh`,
/// `refresh_skip`) is `sync`; the others keep their name (`prepare`, `unprepare`, `abort`, `expire`, `begin`, …).
pub fn txn_event_kind(kind: &str) -> &str {
    match kind {
        "commit" => "land",
        "refresh" | "refresh_skip" => "sync",
        k => k,
    }
}

fn detail(text: Option<String>) -> Value {
    text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn txn_event(rev: i64, id: i64, txn: i64, kind: String, ts: i64, d: Option<String>) -> (i64, u8, i64, Event) {
    let d = detail(d);
    let name = txn_event_kind(&kind).to_string();
    let mut body = Map::new();
    body.insert("revision".into(), json!(rev));
    body.insert("event".into(), json!(name));
    body.insert("txn".into(), json!(txn));
    body.insert("ts".into(), json!(ts));
    match kind.as_str() {
        "commit" => {
            body.insert("target".into(), d.get("target").cloned().unwrap_or(Value::Null));
            body.insert("commit".into(), d.get("landed").or_else(|| d.get("target_tip")).cloned().unwrap_or(Value::Null));
        }
        "refresh" | "refresh_skip" => {
            body.insert("skipped".into(), json!(kind == "refresh_skip"));
        }
        _ => {}
    }
    body.insert("detail".into(), d);
    (rev, 0, id, Event { rev, kind: name, txn: Some(txn), body })
}

#[allow(clippy::too_many_arguments)]
fn notification(rev: i64, id: i64, session: String, txn: Option<i64>, source_txn: Option<i64>, kind: String, severity: String, path: Option<String>, message: String) -> (i64, u8, i64, Event) {
    let body = json!({
        "revision": rev, "event": "invalidate", "txn": txn, "session": session, "notification": id,
        "kind": kind, "severity": severity, "path": path, "message": message, "source": { "txn": source_txn },
    });
    let Value::Object(body) = body else { unreachable!() };
    (rev, 1, id, Event { rev, kind: "invalidate".into(), txn, body })
}

fn lease_event(rev: i64, id: i64, session: Option<String>, event: String, ts: i64, d: Option<String>) -> (i64, u8, i64, Event) {
    let d = detail(d);
    let body = json!({ "revision": rev, "event": event, "lease": d.get("lease").cloned().unwrap_or(Value::Null), "session": session, "ts": ts });
    let Value::Object(body) = body else { unreachable!() };
    (rev, 2, id, Event { rev, kind: event, txn: None, body })
}

/// Events with `lo < rev <= hi`, oldest first; with `limit`, only the newest `limit` + 1 of each table (to see where
/// a truncated history starts). Returns the events (sorted by revision, then table, then row) and, per table, whether
/// it had more than `limit`, with the revision of the first one left out.
fn read(db: &SqliteStore, lo: i64, hi: i64, limit: Option<usize>) -> StoreResult<(Vec<Event>, Option<i64>)> {
    let tail = |order: &str| match limit {
        Some(n) => format!("ORDER BY {order} DESC, id DESC LIMIT {}", n + 1),
        None => format!("ORDER BY {order}, id"),
    };
    let c = db.conn();
    let mut rows: Vec<(i64, u8, i64, Event)> = vec![];
    let mut cut: Option<i64> = None;
    let mut note_cut = |rs: &mut Vec<(i64, u8, i64, Event)>| {
        if let Some(n) = limit {
            if rs.len() > n {
                let dropped = rs.pop().map(|r| r.0);
                cut = cut.max(dropped);
            }
        }
    };
    {
        let mut st = c.prepare(&format!("SELECT rev, id, txn_id, kind, ts, detail_json FROM txn_event WHERE rev > ?1 AND rev <= ?2 AND kind <> 'state' {}", tail("rev")))?;
        let mut rs = st
            .query_map([lo, hi], |r| Ok(txn_event(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        note_cut(&mut rs);
        rows.extend(rs);
    }
    {
        let mut st = c.prepare(&format!(
            "SELECT created_rev, id, recipient_session, recipient_txn, source_txn, kind, severity, path, message FROM notification WHERE created_rev > ?1 AND created_rev <= ?2 {}",
            tail("created_rev")
        ))?;
        let mut rs = st
            .query_map([lo, hi], |r| Ok(notification(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        note_cut(&mut rs);
        rows.extend(rs);
    }
    {
        let names = LEASE_EVENTS.iter().map(|e| format!("'{e}'")).collect::<Vec<_>>().join(", ");
        let mut st = c.prepare(&format!(
            "SELECT rev, id, session_id, event, ts, detail_json FROM lifecycle WHERE rev > ?1 AND rev <= ?2 AND event IN ({names}) {}",
            tail("rev")
        ))?;
        let mut rs = st
            .query_map([lo, hi], |r| Ok(lease_event(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        note_cut(&mut rs);
        rows.extend(rs);
    }
    rows.sort_by_key(|r| (r.0, r.1, r.2));
    Ok((rows.into_iter().map(|r| r.3).collect(), cut))
}

/// The store's revision and the events up to it, read in one snapshot.
fn snapshot<T>(db: &SqliteStore, f: impl FnOnce(i64) -> StoreResult<T>) -> StoreResult<(i64, T)> {
    db.conn().execute_batch("BEGIN")?;
    let out = (|| {
        let rev = db.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0);
        Ok((rev, f(rev)?))
    })();
    let _ = db.conn().execute_batch("COMMIT");
    out
}

/// The events the server keeps.
#[derive(Debug)]
pub struct EventLog {
    events: VecDeque<Event>,
    /// The sequence number of `events[0]` (a watch's cursor).
    base: u64,
    cap: usize,
    /// Events with a revision up to this one may be missing (etcd's compact revision): a watch must start at or after
    /// it.
    pub compacted: i64,
    /// The store revision read up to.
    pub polled: i64,
}

/// A watch's start is older than what the server keeps: watch from this revision or later, after reading the state
/// again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compacted(pub i64);

impl EventLog {
    /// The newest `cap` events of the store.
    pub fn load(db: &SqliteStore, cap: usize) -> StoreResult<EventLog> {
        let cap = cap.max(1);
        let (rev, (mut events, cut)) = snapshot(db, |rev| read(db, i64::MIN, rev, Some(cap)))?;
        let mut compacted = cut.unwrap_or(0);
        if events.len() > cap {
            compacted = compacted.max(events[events.len() - cap - 1].rev);
        }
        events.retain(|e| e.rev > compacted);
        Ok(EventLog { events: events.into(), base: 0, cap, compacted, polled: rev })
    }

    /// Read the store's new events. True when there were any.
    pub fn poll(&mut self, db: &SqliteStore) -> StoreResult<bool> {
        let lo = self.polled;
        let (rev, (events, _)) = snapshot(db, |rev| if rev > lo { read(db, lo, rev, None) } else { Ok((vec![], None)) })?;
        if rev < self.polled {
            // The store file was replaced by an older one: start again from its revision.
            self.polled = rev;
            return Ok(false);
        }
        self.polled = rev;
        let any = !events.is_empty();
        for e in events {
            self.push(e);
        }
        Ok(any)
    }

    fn push(&mut self, e: Event) {
        self.events.push_back(e);
        while self.events.len() > self.cap {
            let gone = self.events.pop_front().expect("not empty");
            self.base += 1;
            self.compacted = self.compacted.max(gone.rev);
            // A revision is kept whole or not at all.
            while self.events.front().is_some_and(|f| f.rev <= self.compacted) {
                self.events.pop_front();
                self.base += 1;
            }
        }
    }

    /// The cursor of a watch from revision `from`: its first event is the first with a greater revision.
    pub fn start(&self, from: i64) -> Result<u64, Compacted> {
        if from < self.compacted {
            return Err(Compacted(self.compacted));
        }
        let i = self.events.iter().position(|e| e.rev > from).unwrap_or(self.events.len());
        Ok(self.base + i as u64)
    }

    /// The events from `cursor` on, and the cursor after them.
    pub fn since(&self, cursor: u64) -> Result<(Vec<Event>, u64), Compacted> {
        if cursor < self.base {
            return Err(Compacted(self.compacted));
        }
        let i = (cursor - self.base) as usize;
        let out: Vec<Event> = self.events.iter().skip(i).cloned().collect();
        Ok((out, self.base + self.events.len() as u64))
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// A watch's filter: the transactions and event kinds it wants (None: all).
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub txns: Option<Vec<i64>>,
    pub events: Option<Vec<String>>,
    /// Only the `invalidate` events whose warning matches (by path glob, name and kind; spec/policy.md "signals").
    pub warnings: Option<mascc_stig_live::signals::WarningFilter>,
}

impl Filter {
    pub fn wants(&self, e: &Event) -> bool {
        self.txns.as_ref().is_none_or(|t| e.txn.is_some_and(|x| t.contains(&x)))
            && self.events.as_ref().is_none_or(|k| k.contains(&e.kind))
            && (e.kind != "invalidate" || self.warnings.as_ref().is_none_or(|f| {
                let s = |k: &str| e.body.get(k).and_then(Value::as_str);
                let words = mascc_stig_lang::names::words(s("message").unwrap_or("").split('\n').next().unwrap_or(""));
                f.matches(s("kind").unwrap_or(""), s("path"), words.iter().map(String::as_str))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mascc_stig_store::{Store, StoreOptions};

    fn store() -> (tempfile::TempDir, SqliteStore) {
        let d = tempfile::tempdir().unwrap();
        let db = SqliteStore::open(&d.path().join("state.db"), StoreOptions::default()).unwrap();
        (d, db)
    }

    fn event(db: &SqliteStore, txn: i64, kind: &str) {
        db.with_tx(|db| db.insert_txn_event(txn, kind, 1, Some(&json!({ "target": "main", "landed": "abc" })))).unwrap();
    }

    #[test]
    fn events_in_revision_order_and_compaction() {
        let (_d, db) = store();
        let t = db.open_txn_for(&mascc_stig_git::kinds::local().at("r", mascc_stig_core::this_machine(), "/wt"), Some("b"), None, 1, None).unwrap();
        let mut log = EventLog::load(&db, 3).unwrap();
        let start = log.polled;
        assert_eq!(log.compacted, 0);
        for k in ["prepare", "unprepare", "commit"] {
            event(&db, t, k);
        }
        assert!(log.poll(&db).unwrap());
        let c = log.start(start).unwrap();
        let (es, next) = log.since(c).unwrap();
        let kinds: Vec<&str> = es.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["prepare", "unprepare", "land"]);
        assert_eq!(es[2].body["commit"], json!("abc"));
        assert!(es.windows(2).all(|w| w[0].rev < w[1].rev));
        // Two more: the oldest go, and a watch from before them is compacted.
        event(&db, t, "abort");
        event(&db, t, "expire");
        log.poll(&db).unwrap();
        assert_eq!(log.len(), 3);
        assert_eq!(log.since(next).unwrap().0.len(), 2);
        assert_eq!(log.since(c), Err(Compacted(log.compacted)));
        assert_eq!(log.start(start), Err(Compacted(log.compacted)));
        assert!(log.start(log.compacted).is_ok());
        // Loaded again with a small history: the same compaction point.
        let again = EventLog::load(&db, 3).unwrap();
        assert_eq!(again.compacted, log.compacted);
        assert_eq!(again.len(), 3);
    }

    #[test]
    fn filters() {
        let e = Event { rev: 1, kind: "land".into(), txn: Some(7), body: Map::new() };
        assert!(Filter::default().wants(&e));
        assert!(Filter { txns: Some(vec![7]), events: None, warnings: None }.wants(&e));
        assert!(!Filter { txns: Some(vec![8]), events: None, warnings: None }.wants(&e));
        assert!(!Filter { txns: None, events: Some(vec!["abort".into()]), warnings: None }.wants(&e));
    }
}
