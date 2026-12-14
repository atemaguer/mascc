//! How the board lies in the kernel: its tables (kernel records), its one event stream, consistent reads, and the
//! write transaction (one revision, its events, idempotency, metering).
//!
//! Every key starts with the board's scope, `<project>|<board>` (`|` is in no name), inside the kernel tenant of the
//! board's organisation. So revisions are per organisation (§8.1), and every row carries the tenant (the kernel's)
//! and the project and board (the key's).
//!
//! | Table | Key after the scope | Value |
//! |---|---|---|
//! | `board.item` | `<id>` | the item, with the stream position of the event that created it |
//! | `board.channel` | `<channel>` | its seq, first and last post |
//! | `board.cseq` | `<channel>|<seq>` | the item at that seq, and its position |
//! | `board.thread` | `<channel>|<thread>` | the thread's reply count and last item |
//! | `board.tseq` | `<thread>|<n>` | the n-th item of a thread (the root is 0) |
//! | `board.schema` | `<name>|<version>` | a registered schema |
//! | `board.grants` | (none) | the board's grants |
//! | `board.idem` | (the project's, `<project>|idem|<principal>|<profile>|<key>`) | an idempotent write's request digest and answer |
//! | `board.meter` | (the project's, `<project>`) | the project's counters |
//! | `board.actor` | (the project's, `<project>|<actor>`) | when an actor first wrote |

use crate::access::Caller;
use crate::cursor::Cursor;
use crate::error::{abort, BoardError, Result};
use crate::model::Actor;
use crate::Board;
use mascc_kernel::envelope::Envelope;
use mascc_kernel::{EventType, NewEvent, Store, Txn, TxnEnd};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const ITEM: &str = "board.item";
pub(crate) const CHANNEL: &str = "board.channel";
pub(crate) const CSEQ: &str = "board.cseq";
pub(crate) const THREAD: &str = "board.thread";
pub(crate) const TSEQ: &str = "board.tseq";
pub(crate) const SCHEMA: &str = "board.schema";
pub(crate) const GRANTS: &str = "board.grants";
pub(crate) const IDEM: &str = "board.idem";
pub(crate) const METER: &str = "board.meter";
pub(crate) const ACTOR: &str = "board.actor";
/// The boards made by an `Open` (§2.1), key `<project>|<board>`: written by an amend, which takes no revision.
pub(crate) const MADE: &str = "board.made";

/// The longest idempotency key, in bytes (§4.1).
pub const MAX_IDEMPOTENCY_KEY: usize = 128;

/// A number in a key, so that key order is numeric order.
pub(crate) fn num(n: u64) -> String {
    format!("{n:020}")
}

/// Reads, inside a write transaction or outside one.
pub(crate) trait Rd {
    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Vec<u8>>>;
    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<(String, Vec<u8>)>>;
    /// The tenant's head revision and a stream's last sequence, as this read sees them.
    fn log_head(&mut self, stream: &str) -> Result<(u64, u64)>;
    /// `(seq, revision)` of up to `n` events of a stream from `from_seq`, where this read can see them (not inside a
    /// write transaction; not behind the log's retention): None where it cannot.
    fn stream_revisions(&mut self, _stream: &str, _from_seq: u64, _n: usize) -> Result<Option<Vec<(u64, u64)>>> {
        Ok(None)
    }
}

pub(crate) fn decode<T: DeserializeOwned>(what: &str, v: &[u8]) -> Result<T> {
    serde_json::from_slice(v).map_err(|e| BoardError::internal(format!("stored {what} does not decode: {e}")))
}

pub(crate) fn encode<T: Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).expect("board values serialise")
}

pub(crate) fn get_json<T: DeserializeOwned>(rd: &mut dyn Rd, table: &str, key: &str) -> Result<Option<T>> {
    rd.get_raw(table, key)?.map(|v| decode(table, &v)).transpose()
}

/// Every record of a table under a prefix, in key order.
pub(crate) fn scan_json<T: DeserializeOwned>(rd: &mut dyn Rd, table: &str, prefix: &str) -> Result<Vec<(String, T)>> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = rd.scan_raw(table, prefix, after.as_deref(), 500)?;
        let n = page.len();
        for (k, v) in page {
            out.push((k.clone(), decode(table, &v)?));
            after = Some(k);
        }
        if n < 500 {
            return Ok(out);
        }
    }
}

struct StoreRd<'a> {
    store: &'a dyn Store,
    tenant: &'a mascc_kernel::Tenant,
}

impl Rd for StoreRd<'_> {
    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.store.get(self.tenant, table, key)?.map(|r| r.value))
    }
    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<(String, Vec<u8>)>> {
        Ok(self.store.scan(self.tenant, table, prefix, after, limit)?.records.into_iter().map(|r| (r.key, r.value)).collect())
    }
    fn log_head(&mut self, stream: &str) -> Result<(u64, u64)> {
        let head = self.store.head(self.tenant)?;
        Ok((head, self.store.read_stream(self.tenant, stream, u64::MAX >> 2, 1)?.last_seq))
    }
    fn stream_revisions(&mut self, stream: &str, from_seq: u64, n: usize) -> Result<Option<Vec<(u64, u64)>>> {
        match self.store.read_stream(self.tenant, stream, from_seq.max(1), n) {
            Ok(p) => Ok(Some(p.events.into_iter().map(|e| (e.seq, e.revision)).collect())),
            Err(mascc_kernel::Error::Compacted { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

struct TxnRd<'a>(&'a mut dyn Txn);

impl Rd for TxnRd<'_> {
    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(table, key)?.map(|r| r.value))
    }
    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<(String, Vec<u8>)>> {
        Ok(self.0.scan(table, prefix, after, limit)?.into_iter().map(|r| (r.key, r.value)).collect())
    }
    fn log_head(&mut self, stream: &str) -> Result<(u64, u64)> {
        Ok((self.0.revision() - 1, self.0.last_seq_raw(stream)?))
    }
}

/// A stored item: the item, and the position of the event that created it (an item id is a cursor, §2.11).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredItem {
    pub item: crate::Item,
    pub posted_rev: u64,
    pub posted_seq: u64,
}

impl StoredItem {
    /// The position just after the event that created the item.
    pub fn cursor(&self, tag: u64) -> Cursor {
        Cursor::new(tag, self.posted_rev, self.posted_seq + 1)
    }
}

/// A channel's record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChannelRec {
    pub name: String,
    pub last_seq: u64,
    pub created_rev: u64,
    pub last_rev: u64,
    /// The stream position of the last item.posted in it.
    pub last_eseq: u64,
}

/// A thread's record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ThreadRec {
    pub root: String,
    /// Items after the root.
    pub replies: u64,
    pub last: String,
    pub last_eseq: u64,
}

/// An entry of a seq index (`board.cseq`, `board.tseq`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SeqEntry {
    pub id: String,
    pub eseq: u64,
    /// The item's author, as `inbox::actor_key` (a thread's entries, from the read state per thread, §7.4; absent in
    /// a channel's, and in entries written before it was kept: then the item says).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IdemRec {
    digest: String,
    answer: serde_json::Value,
    revision: u64,
    cursor_rev: u64,
    cursor_seq: u64,
    /// The board the write was on (the boards of a project share the keys' scope, §4.1). Absent in records written
    /// before keys were shared: the board of the key's own scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    board: Option<String>,
}

/// The header of every answer (§8.1, §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The tenant's revision after the call.
    pub revision: u64,
    /// For a write: the position after its events; for a read: where its snapshot was taken.
    pub cursor: Cursor,
    /// A repeat of an idempotent write: nothing was written, the first answer is given again.
    pub replayed: bool,
}

/// What a write's body found.
pub(crate) enum Outcome<A> {
    /// It changed something: commit.
    Changed(A),
    /// It changed nothing (a repeated reaction, a schema registered again): take no revision.
    Unchanged(A),
}

/// An idempotency key with the digest of its request.
pub(crate) struct Idem {
    pub key: String,
    pub digest: String,
}

/// The digest of a request: the operation and its JSON.
pub(crate) fn digest(op: &str, request: &impl Serialize) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(op.as_bytes());
    h.update([0]);
    h.update(serde_json::to_vec(request).expect("requests serialise"));
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A write in progress: the kernel transaction, the board, the caller, and what the write will append.
///
/// The parts of the board beside the core (tasks, inboxes) write through it too: [`Ctx::emit`] for events,
/// [`Ctx::put`] for records, [`Ctx::meter`] for counters, in the same transaction as the call that caused them.
pub(crate) struct Ctx<'a> {
    pub txn: &'a mut dyn Txn,
    pub board: &'a Board,
    pub caller: &'a Caller,
    base_seq: u64,
    events: Vec<NewEvent>,
    meter: BTreeMap<String, u64>,
}

impl Rd for Ctx<'_> {
    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Vec<u8>>> {
        TxnRd(&mut *self.txn).get_raw(table, key)
    }
    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<(String, Vec<u8>)>> {
        TxnRd(&mut *self.txn).scan_raw(table, prefix, after, limit)
    }
    fn log_head(&mut self, stream: &str) -> Result<(u64, u64)> {
        TxnRd(&mut *self.txn).log_head(stream)
    }
}

impl Ctx<'_> {
    pub fn revision(&self) -> u64 {
        self.txn.revision()
    }

    pub fn now_ms(&self) -> i64 {
        self.txn.now_ms()
    }

    pub fn put<T: Serialize>(&mut self, table: &str, key: &str, value: &T) -> Result<()> {
        Ok(self.txn.put(table, key, &encode(value), mascc_kernel::Expect::Any)?)
    }

    /// Remove a record; whether there was one.
    pub fn delete(&mut self, table: &str, key: &str) -> Result<bool> {
        Ok(self.txn.delete(table, key, mascc_kernel::Expect::Any)?)
    }

    // ---- the kernel's leases (a part's, §6.2: the fencing token is the revision that took the lease) ----

    pub fn lease(&mut self, name: &str) -> Result<Option<mascc_kernel::Lease>> {
        Ok(self.txn.lease(name)?)
    }

    pub fn acquire_lease(&mut self, name: &str, holder: &str, ttl: Option<std::time::Duration>) -> std::result::Result<mascc_kernel::Lease, mascc_kernel::Error> {
        self.txn.acquire_lease(name, holder, ttl)
    }

    pub fn renew_lease(&mut self, name: &str, token: u64, ttl: Option<std::time::Duration>) -> Result<mascc_kernel::Lease> {
        Ok(self.txn.renew_lease(name, token, ttl)?)
    }

    pub fn release_lease(&mut self, name: &str, token: u64) -> Result<()> {
        self.txn.release_lease(name, token)?;
        Ok(())
    }

    pub fn expire_lease(&mut self, name: &str) -> Result<()> {
        self.txn.expire_lease(name)?;
        Ok(())
    }

    /// Remove a lease and its stream, whatever their state (a board's delete, §2.12).
    pub fn drop_lease(&mut self, name: &str) -> Result<()> {
        self.txn.delete_raw(mascc_kernel::lease::LEASE_TABLE, name)?;
        self.txn.clear_stream_raw(&mascc_kernel::lease::lease_stream(name))?;
        Ok(())
    }

    /// Add to a metering counter of the board's project (§9.5).
    pub fn meter(&mut self, counter: &str, n: u64) {
        *self.meter.entry(counter.to_string()).or_insert(0) += n;
    }

    /// Append an event (§8.2) to the board's log in this write; its sequence in the board's stream.
    pub fn emit(&mut self, ty: &str, subject: Option<&str>, channel: Option<&str>, thread: Option<&str>, actor: Option<&Actor>, data: serde_json::Value) -> Result<u64> {
        let et: EventType = ty.parse().map_err(|_| BoardError::internal(format!("event type {ty} has no major version")))?;
        let seq = self.base_seq + self.events.len() as u64 + 1;
        let dataschema = dataschema_of(ty, &data);
        let mut env = Envelope::new(crate::ids::new_id(self.now_ms()), self.board.source(), &et, data)?.time_ms(self.now_ms());
        if let Some(d) = dataschema {
            env = env.dataschema(d);
        }
        if let Some(s) = subject {
            env = env.subject(s);
        }
        if let Some(c) = channel {
            env = env.extension("channel", c);
        }
        if let Some(t) = thread {
            env = env.extension("thread", t);
        }
        if let Some(a) = actor {
            env = env.extension("actor", serde_json::to_value(a).expect("actors serialise"));
        }
        self.events.push(NewEvent::new(ty, encode(&env)));
        Ok(seq)
    }
}

/// An event's `dataschema` (§8.2): `<name>@<version>` when its body carries exactly one block of typed data (the
/// body's item: the body itself, or under the key a part names for its event type, else `item`), none with several
/// or none.
fn dataschema_of(ty: &str, body: &serde_json::Value) -> Option<String> {
    let key = crate::part::all().iter().find_map(|p| p.event_item_key(ty));
    let item = if body.get("data").is_some_and(|d| d.is_array()) { body } else { key.and_then(|k| body.get(k)).or_else(|| body.get("item"))? };
    match item.get("data")?.as_array()?.as_slice() {
        [b] => Some(format!("{}@{}", b.get("schema")?.as_str()?, b.get("version")?.as_u64()?)),
        _ => None,
    }
}

/// A consistent view of the board's records.
pub(crate) struct Snap {
    pub head: u64,
    pub last_seq: u64,
}

impl Board {
    pub(crate) fn key(&self, parts: &[&str]) -> String {
        let mut k = self.scope().to_string();
        for p in parts {
            k.push('|');
            k.push_str(p);
        }
        k
    }

    /// A key prefix: the scope and these parts, ending in `|`.
    pub(crate) fn prefix(&self, parts: &[&str]) -> String {
        let mut k = self.key(parts);
        k.push('|');
        k
    }

    pub(crate) fn project_key(&self, parts: &[&str]) -> String {
        let mut k = self.inner.config.address.project.to_string();
        for p in parts {
            k.push('|');
            k.push_str(p);
        }
        k
    }

    pub(crate) fn cursor_of(&self, s: &Snap) -> Cursor {
        Cursor::new(self.inner.tag, s.head + 1, s.last_seq + 1)
    }

    fn last_seq_outside(&self) -> Result<u64> {
        Ok(self.inner.store.read_stream(&self.inner.tenant, &self.inner.stream, u64::MAX >> 2, 1)?.last_seq)
    }

    /// Run `f` on a consistent snapshot: every record it reads is as of one revision, `Snap::head`.
    ///
    /// Reads go to the store directly and are checked against the tenant's head before and after (revisions are
    /// gapless, so an unchanged head means no write committed in between); after three tries they run inside a write
    /// transaction that is rolled back (taking no revision).
    pub(crate) fn snapshot<T>(&self, mut f: impl FnMut(&mut dyn Rd) -> Result<T>) -> Result<(T, Snap)> {
        let (store, tenant) = (&*self.inner.store, &self.inner.tenant);
        for _ in 0..3 {
            let h1 = store.head(tenant)?;
            let last_seq = self.last_seq_outside()?;
            let out = f(&mut StoreRd { store, tenant })?;
            if store.head(tenant)? == h1 {
                return Ok((out, Snap { head: h1, last_seq }));
            }
        }
        let mut out = None;
        let mut snap = None;
        store.transact(tenant, &mut |txn| {
            let last_seq = txn.last_seq_raw(&self.inner.stream)?;
            snap = Some(Snap { head: txn.revision() - 1, last_seq });
            out = Some(f(&mut TxnRd(txn)).map_err(abort)?);
            Ok(TxnEnd::Rollback(vec![]))
        })?;
        Ok((out.expect("the body ran"), snap.expect("the body ran")))
    }

    /// A write: `body` once, in one kernel transaction that takes one revision, with its events appended and the
    /// metering counters updated in the same transaction. With an idempotency key, a repeat of the same request returns
    /// the first answer (`replayed`), and another request under the key fails with `idempotency-key-reused`.
    pub(crate) fn write<A: Serialize + DeserializeOwned>(&self, caller: &Caller, idem: Option<Idem>, body: impl FnOnce(&mut Ctx) -> Result<Outcome<A>>) -> Result<(A, Header)> {
        self.write_on(caller, idem, true, body)
    }

    /// [`Board::write`]; `must_exist`: on a board that was deleted (§2.12, on any server of the store) and not made
    /// again it fails with `not-found` reason `board` in its transaction, so that no write lands in a deleted board.
    /// (A board never made is the server's to refuse, §2.1: in the library its first write makes it.)
    pub(crate) fn write_on<A: Serialize + DeserializeOwned>(
        &self,
        caller: &Caller,
        idem: Option<Idem>,
        must_exist: bool,
        body: impl FnOnce(&mut Ctx) -> Result<Outcome<A>>,
    ) -> Result<(A, Header)> {
        let mut body = Some(body);
        // A key's scope is the tenant (the kernel's), the project, the principal and the profile: two agents of one
        // person never share a key, and the boards of a project do (§4.1).
        let profile = caller.profile.as_ref().map(|p| p.to_string()).unwrap_or_default();
        let idem_key = idem.as_ref().map(|i| self.project_key(&["idem", &caller.principal.to_string(), &profile, &i.key]));
        if let Some(i) = &idem {
            if i.key.is_empty() {
                return Err(BoardError::field("idempotency_key: empty"));
            }
            if i.key.len() > MAX_IDEMPOTENCY_KEY {
                return Err(BoardError::too_large(format!("idempotency_key: {} bytes, at most {MAX_IDEMPOTENCY_KEY}", i.key.len())));
            }
        }
        // Taken out, not copied: two writes of this process at once must not both add the same counts. Put back unless
        // the write commits them.
        let pending = self.inner.take_pending();
        enum Done<A> {
            Replay(IdemRec),
            Unchanged(A, Snap),
            Committed(A, u64),
        }
        let mut done: Option<Done<A>> = None;
        let result = self.inner.store.transact(&self.inner.tenant, &mut |txn| {
            if let Some(k) = &idem_key {
                if let Some(v) = txn.get(IDEM, k)? {
                    done = Some(Done::Replay(decode("idempotency record", &v.value).map_err(abort)?));
                    return Ok(TxnEnd::Rollback(vec![]));
                }
            }
            let base_seq = txn.last_seq_raw(&self.inner.stream)?;
            let mut ctx = Ctx { txn, board: self, caller, base_seq, events: vec![], meter: BTreeMap::new() };
            if must_exist && crate::delete::deleted_in(self, &mut ctx).map_err(abort)? {
                return Err(abort(crate::delete::no_board(self)));
            }
            let f = body.take().expect("a write's body runs once");
            let out = f(&mut ctx).map_err(abort)?;
            let answer = match out {
                Outcome::Unchanged(a) if ctx.events.is_empty() => {
                    let head = ctx.revision() - 1;
                    done = Some(Done::Unchanged(a, Snap { head, last_seq: base_seq }));
                    return Ok(TxnEnd::Rollback(vec![]));
                }
                Outcome::Unchanged(a) | Outcome::Changed(a) => a,
            };
            ctx.meter(crate::meter::CALLS, 1);
            self.record_actor(&mut ctx).map_err(abort)?;
            let last_seq = base_seq + ctx.events.len() as u64;
            let events = std::mem::take(&mut ctx.events);
            let meter = std::mem::take(&mut ctx.meter);
            let rev = ctx.revision();
            let txn = ctx.txn;
            txn.append(&self.inner.stream, &events, mascc_kernel::ExpectSeq::Seq(base_seq))?;
            self.add_meter(txn, &meter, &pending).map_err(abort)?;
            if let (Some(k), Some(i)) = (&idem_key, &idem) {
                let rec = IdemRec {
                    digest: i.digest.clone(),
                    answer: serde_json::to_value(&answer).expect("answers serialise"),
                    revision: rev,
                    cursor_rev: rev,
                    cursor_seq: last_seq + 1,
                    board: Some(self.inner.config.address.board.clone()),
                };
                txn.put(IDEM, k, &encode(&rec), mascc_kernel::Expect::Absent)?;
            }
            done = Some(Done::Committed(answer, last_seq));
            Ok(TxnEnd::Commit(vec![]))
        });
        let committed = matches!((&result, &done), (Ok(_), Some(Done::Committed(..))));
        if !committed {
            self.inner.put_back_pending(pending);
        }
        let result = match result {
            Ok(r) => r,
            Err(e) => return Err(self.fail(self.kernel_err(e))),
        };
        match done.expect("the transaction ran") {
            Done::Committed(a, last_seq) => {
                let rev = result.revision.expect("committed");
                Ok((a, Header { revision: rev, cursor: Cursor::new(self.inner.tag, rev, last_seq + 1), replayed: false }))
            }
            Done::Unchanged(a, snap) => Ok((a, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false })),
            Done::Replay(rec) => {
                let i = idem.expect("a replay has a key");
                if rec.digest != i.digest {
                    return Err(self.fail(BoardError::conflict(
                        "idempotency-key-reused",
                        format!("the idempotency key {:?} was used for another request", i.key),
                    )));
                }
                let answer = serde_json::from_value(rec.answer).map_err(|e| BoardError::internal(format!("stored answer: {e}")))?;
                let here = rec.board.as_deref().is_none_or(|b| b == self.inner.config.address.board);
                if here {
                    let head = self.inner.store.head(&self.inner.tenant).map_err(BoardError::from)?;
                    return Ok((answer, Header { revision: head, cursor: Cursor::new(self.inner.tag, rec.cursor_rev, rec.cursor_seq), replayed: true }));
                }
                // First written on another board of the project: its cursor is that board's, so give this board's now.
                let ((), snap) = self.snapshot(|_| Ok(())).map_err(|e| self.fail(e))?;
                Ok((answer, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: true }))
            }
        }
    }

    /// Fill in the tenant's revision of a failed call.
    pub(crate) fn fail(&self, mut e: BoardError) -> BoardError {
        if e.revision == 0 {
            e.revision = self.inner.store.head(&self.inner.tenant).unwrap_or(0);
        }
        e
    }
}
