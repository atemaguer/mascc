//! Metering (spec/board.md §9.5): counters per project, from the first version, whether or not anything reads them.
//!
//! Counters a write changes are added in the write's own transaction, beside its events. Reads write nothing, so
//! what they count (calls, waits, streams opened) is kept in memory and added with the next write, or by
//! [`Board::flush_meter`] (the reaper calls it every tick, and when it stops), which takes no revision: so the counts
//! of a server that only reads reach the store too, and several servers on one database add up. Counters are named
//! strings, so the parts beside the core add theirs (the work layer's `claims_taken`) with no change here.

use crate::access::Caller;
use crate::error::Result;
use crate::model::Tier;
use crate::store::{get_json, Ctx, Header, ACTOR, METER};
use crate::Board;
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

/// Calls answered (writes, reads, waits, streams).
pub const CALLS: &str = "calls";
pub const ITEMS_WRITTEN: &str = "items_written";
/// Items delivered in a digest or a wake (the inbox part).
pub const ITEMS_DELIVERED: &str = "items_delivered";
/// Bytes of item content written (title, text, data), edits included.
pub const BYTES_STORED: &str = "bytes_stored";
pub const WAITS: &str = "waits";
pub const STREAMS_OPENED: &str = "streams_opened";
/// Distinct actors that have written: agents (under a profile, or services) apart from people.
pub const ACTIVE_AGENTS: &str = "active_agents";
pub const ACTIVE_PEOPLE: &str = "active_people";
pub const WAKES_CREATED: &str = "wakes_created";
pub const WAKES_DEFERRED: &str = "wakes_deferred";

/// A project's counters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Meter {
    pub project: String,
    /// Totals since the project began.
    pub counters: BTreeMap<String, u64>,
    /// Streams and waits open now, in this process.
    pub open_streams: u64,
}

impl crate::board::Inner {
    pub(crate) fn count_read(&self) {
        self.add_pending(CALLS, 1);
    }

    pub(crate) fn add_pending(&self, counter: &str, n: u64) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *p.entry(counter.to_string()).or_insert(0) += n;
    }

    pub(crate) fn pending_meter(&self) -> BTreeMap<String, u64> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The counts kept in memory, taken out (to be written; [`Self::put_back_pending`] if they were not).
    pub(crate) fn take_pending(&self) -> BTreeMap<String, u64> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Counts taken out but not written: kept in memory again.
    pub(crate) fn put_back_pending(&self, taken: BTreeMap<String, u64>) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (k, n) in taken {
            *p.entry(k).or_insert(0) += n;
        }
    }
}

impl Board {
    pub(crate) fn add_meter(&self, txn: &mut dyn mascc_kernel::Txn, delta: &BTreeMap<String, u64>, pending: &BTreeMap<String, u64>) -> Result<()> {
        let key = self.project_key(&[]);
        let mut counters: BTreeMap<String, u64> = match txn.get(METER, &key)? {
            Some(r) => crate::store::decode("meter", &r.value)?,
            None => BTreeMap::new(),
        };
        for (k, n) in delta.iter().chain(pending.iter()) {
            *counters.entry(k.clone()).or_insert(0) += n;
        }
        txn.put(METER, &key, &crate::store::encode(&counters), mascc_kernel::Expect::Any)?;
        Ok(())
    }

    /// Write the counts kept in memory (what reads counted) to the project's counters, taking no revision (an amend:
    /// no event, no wake). Whether there were any. On an error they stay in memory for the next try.
    pub fn flush_meter(&self) -> Result<bool> {
        let pending = self.inner.take_pending();
        if pending.is_empty() {
            return Ok(false);
        }
        let key = self.project_key(&[]);
        let added = self.inner.store.amend(&self.inner.tenant, METER, &key, &mut |old| {
            let mut counters: BTreeMap<String, u64> = match old {
                Some(v) => serde_json::from_slice(v).map_err(|e| mascc_kernel::Error::Corrupt(format!("meter {key}: {e}")))?,
                None => BTreeMap::new(),
            };
            for (k, n) in &pending {
                *counters.entry(k.clone()).or_insert(0) += n;
            }
            Ok(Some(crate::store::encode(&counters)))
        });
        match added {
            Ok(_) => Ok(true),
            Err(e) => {
                self.inner.put_back_pending(pending);
                Err(e.into())
            }
        }
    }

    /// Count the caller as an active actor of the project the first time it writes.
    pub(crate) fn record_actor(&self, ctx: &mut Ctx) -> Result<()> {
        let actor = ctx.caller.actor();
        let key = self.project_key(&[&format!("{}|{}", actor.principal, actor.profile.as_ref().map(|p| p.as_str()).unwrap_or(""))]);
        if get_json::<i64>(ctx, ACTOR, &key)?.is_some() {
            return Ok(());
        }
        let now = ctx.now_ms();
        ctx.put(ACTOR, &key, &now)?;
        let counter = if self.tier_of(ctx.caller) == Tier::Person { ACTIVE_PEOPLE } else { ACTIVE_AGENTS };
        ctx.meter(counter, 1);
        Ok(())
    }

    /// The project's counters (needs `manage` on the board). What this process's reads counted and has not written yet
    /// is included (another server's, once it has written or flushed them).
    pub fn meter(&self, caller: &Caller) -> Result<(Meter, Header)> {
        let (mut counters, snap) = self
            .snapshot(|rd| {
                self.check(rd, caller, None, Verb::Manage)?;
                Ok(get_json::<BTreeMap<String, u64>>(rd, METER, &self.project_key(&[]))?.unwrap_or_default())
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        for (k, n) in self.inner.pending_meter() {
            *counters.entry(k).or_insert(0) += n;
        }
        let m = Meter { project: self.inner.config.address.project.to_string(), counters, open_streams: self.inner.streams_open.load(Ordering::SeqCst) };
        Ok((m, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }
}
