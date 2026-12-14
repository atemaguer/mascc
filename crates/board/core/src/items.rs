//! Items, threads and channels (spec/board.md §2.2–§2.4, §3, §4, §8.6): posting and replying with their conditions,
//! edit, delete (tombstones), react, labels with compare-and-set, and the reads (`Read`, `Threads`, `Channels`).

use crate::access::Caller;
use crate::channel;
use crate::cursor::Cursor;
use crate::error::{BoardError, Code, Result};
use crate::events::types;
use crate::filter::ItemFilter;
use crate::model::{message_kinds, Actor, ChannelInfo, DataBlock, Item, Reaction, Ref, ThreadInfo};
use crate::store::{get_json, num, scan_json, ChannelRec, Ctx, Header, Idem, Outcome, Rd, SeqEntry, StoredItem, ThreadRec, CHANNEL, CSEQ, ITEM, THREAD, TSEQ};
use crate::Board;
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_TITLE: usize = 256;
pub const MAX_TEXT: usize = 16_384;
pub const MAX_REFS: usize = 64;
pub const MAX_TO: usize = 64;
pub const MAX_LABELS: usize = 32;
pub const MAX_LABEL_KEY: usize = 64;
pub const MAX_LABEL_VALUE: usize = 256;
pub const MAX_REACTION: usize = 32;
/// The most item ids a `newer` conflict names.
pub const MAX_NEWER: usize = 16;
pub const DEFAULT_READ_LIMIT: usize = 50;
pub const MAX_READ_LIMIT: usize = 500;
/// The prefix of the labels the board keeps itself (§3.5).
pub const RESERVED_LABEL_PREFIX: &str = "mascc.";

/// A new thread in a channel (`Post`). Build with `..Default::default()`: fields may be added.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Post {
    pub channel: String,
    /// The message's kind (§7.1): an open string; empty is `note`.
    pub message_kind: String,
    pub title: String,
    pub text: String,
    pub to: Vec<Actor>,
    pub labels: BTreeMap<String, String>,
    pub data: Vec<DataBlock>,
    pub refs: Vec<Ref>,
}

impl Post {
    pub fn new(channel: impl Into<String>, text: impl Into<String>) -> Post {
        Post { channel: channel.into(), text: text.into(), ..Default::default() }
    }
}

/// A reply in a thread (`Reply`): it answers `reply_to`, any item of the thread.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Reply {
    pub reply_to: String,
    /// The message's kind (§7.1): an open string; empty is `note`.
    pub message_kind: String,
    pub title: String,
    pub text: String,
    pub to: Vec<Actor>,
    pub labels: BTreeMap<String, String>,
    pub data: Vec<DataBlock>,
    pub refs: Vec<Ref>,
    /// A token the parts check before the reply is stored (the work layer: in a task's thread, the claimant's fencing
    /// token, §6.2; one that is not the task's current claim's, or not the caller's, fails with `claim-lost`).
    pub claim_token: Option<u64>, // part-slot
}

impl Reply {
    pub fn new(reply_to: impl Into<String>, text: impl Into<String>) -> Reply {
        Reply { reply_to: reply_to.into(), text: text.into(), ..Default::default() }
    }
}

/// A message kind as a request gives it (empty: `note`), checked (§7.1): `invalid` reason `kind` if it is not one.
pub(crate) fn message_kind_of(kind: &str) -> Result<&str> {
    let k = if kind.is_empty() { message_kinds::NOTE } else { kind };
    message_kinds::check(k).map_err(|e| BoardError::invalid("kind", e))?;
    Ok(k)
}

/// The conditions and key of a write (§4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WriteOptions {
    /// A repeat with the same key and request returns the first answer (§4.1).
    #[serde(skip)]
    pub idempotency_key: Option<String>,
    /// Post, reply: only if nothing newer was posted in the channel (post) or thread (reply) since this cursor or
    /// item id; else `conflict` reason `newer` (§4.2).
    pub after: Option<String>,
    /// Edit, delete, label: only if the item is at this revision; else `conflict` reason `revision`.
    pub if_revision: Option<u64>,
    /// Post, reply: the item whose wake this post answers, for the chain's hops (§7.7). None: the newest item that
    /// woke the author in the thread in the last hour.
    pub caused_by: Option<String>,
}

impl WriteOptions {
    pub fn idempotent(key: impl Into<String>) -> WriteOptions {
        WriteOptions { idempotency_key: Some(key.into()), ..Default::default() }
    }

    pub fn after(cursor: impl Into<String>) -> WriteOptions {
        WriteOptions { after: Some(cursor.into()), ..Default::default() }
    }

    pub fn if_revision(r: u64) -> WriteOptions {
        WriteOptions { if_revision: Some(r), ..Default::default() }
    }

    pub fn caused_by(item: impl Into<String>) -> WriteOptions {
        WriteOptions { caused_by: Some(item.into()), ..Default::default() }
    }
}

/// What `Edit` changes: the fields given (§3.4).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Edit {
    pub title: Option<String>,
    pub text: Option<String>,
    pub data: Option<Vec<DataBlock>>,
    pub refs: Option<Vec<Ref>>,
    pub to: Option<Vec<Actor>>,
}

/// One expectation of a label compare-and-set: the key has this value now (None: is unset).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LabelExpectation {
    pub key: String,
    pub value: Option<String>,
}

impl LabelExpectation {
    pub fn is(key: impl Into<String>, value: impl Into<String>) -> LabelExpectation {
        LabelExpectation { key: key.into(), value: Some(value.into()) }
    }

    pub fn unset(key: impl Into<String>) -> LabelExpectation {
        LabelExpectation { key: key.into(), value: None }
    }
}

/// What `Label` does in one write (§3.5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LabelChange {
    pub set: BTreeMap<String, String>,
    pub remove: Vec<String>,
    pub expect: Vec<LabelExpectation>,
}

/// The answer of `Post` and `Reply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Posted {
    pub item: Item,
    /// This post created the channel (`channel.created`).
    pub channel_created: bool,
    /// An identical item from the same agent was posted within the window (§7.7): `item` is that one, and nothing
    /// new was stored.
    pub duplicate: bool,
    /// What happened to each addressee's wake (§7.7).
    pub deliveries: Vec<crate::inbox::Delivery>,
}

/// What `Read` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Channel(String),
    /// A thread, by its id (the root's).
    Thread(String),
}

/// A `Read` (§8.6): the items of a channel or thread in seq order, after a cursor or before one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRequest {
    pub scope: Scope,
    /// The items posted after this cursor or item id.
    pub after: Option<String>,
    /// The items posted before it (the last `limit` of them).
    pub before: Option<String>,
    /// Default 50, at most 500.
    pub limit: usize,
    /// With neither `after` nor `before`: the oldest `limit` items instead of the newest (`more`: there are newer
    /// ones). With either: `invalid`.
    pub from_start: bool,
    /// Only the items it matches; `limit` and `more` count those (§8.6).
    pub filter: ItemFilter,
}

impl ReadRequest {
    pub fn channel(c: impl Into<String>) -> ReadRequest {
        ReadRequest { scope: Scope::Channel(c.into()), after: None, before: None, limit: DEFAULT_READ_LIMIT, from_start: false, filter: ItemFilter::default() }
    }

    pub fn thread(id: impl Into<String>) -> ReadRequest {
        ReadRequest { scope: Scope::Thread(id.into()), after: None, before: None, limit: DEFAULT_READ_LIMIT, from_start: false, filter: ItemFilter::default() }
    }

    pub fn after(mut self, cursor: impl Into<String>) -> ReadRequest {
        self.after = Some(cursor.into());
        self
    }

    pub fn before(mut self, cursor: impl Into<String>) -> ReadRequest {
        self.before = Some(cursor.into());
        self
    }

    pub fn limit(mut self, n: usize) -> ReadRequest {
        self.limit = n;
        self
    }

    /// Read from the start: the oldest `limit` items (§8.6).
    pub fn from_start(mut self) -> ReadRequest {
        self.from_start = true;
        self
    }

    /// Only the items `f` matches.
    pub fn filter(mut self, f: ItemFilter) -> ReadRequest {
        self.filter = f;
        self
    }
}

/// A page of `Threads` (§8.6): a channel's threads, newest activity first, with activity before `before`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadsRequest {
    pub channel: String,
    /// Threads whose last activity is before this cursor or item id: the previous page's [`ThreadsAnswer::next`].
    pub before: Option<String>,
    /// Default 50, at most 500.
    pub limit: usize,
    /// Only the threads whose root it matches.
    pub filter: ItemFilter,
    /// The work layer's: only the threads whose root is a task in one of these states.
    pub task_states: Vec<crate::TaskState>, // part-slot
}

impl ThreadsRequest {
    pub fn new(channel: impl Into<String>) -> ThreadsRequest {
        ThreadsRequest { channel: channel.into(), before: None, limit: DEFAULT_READ_LIMIT, ..Default::default() }
    }

    /// Only the threads whose root `f` matches.
    pub fn filter(mut self, f: ItemFilter) -> ThreadsRequest {
        self.filter = f;
        self
    }

    pub fn before(mut self, cursor: impl Into<String>) -> ThreadsRequest {
        self.before = Some(cursor.into());
        self
    }

    pub fn limit(mut self, n: usize) -> ThreadsRequest {
        self.limit = n;
        self
    }
}

/// The answer of `Threads`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ThreadsAnswer {
    pub threads: Vec<ThreadInfo>,
    /// More threads, with older activity, lie beyond the limit.
    pub more: bool,
    /// When `more`: the `before` of the next page (a cursor just before the last thread's last item).
    pub next: Option<Cursor>,
    pub header: Header,
}

/// The answer of `Read`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ReadAnswer {
    pub items: Vec<Item>,
    /// More items lie beyond the limit in the direction read.
    pub more: bool,
    /// The snapshot's cursor: `Wait` from it and nothing after the read is missed.
    pub header: Header,
}

fn bytes_of(i: &Item) -> u64 {
    (i.title.len() + i.text.len() + i.data.iter().map(|b| serde_json::to_vec(&b.data).map(|v| v.len()).unwrap_or(0)).sum::<usize>()) as u64
}

pub(crate) fn check_text(title: &str, text: &str) -> Result<()> {
    if title.len() > MAX_TITLE {
        return Err(BoardError::too_large(format!("title: {} bytes, at most {MAX_TITLE}", title.len())));
    }
    if title.contains('\n') {
        return Err(BoardError::field("title: one line"));
    }
    if text.len() > MAX_TEXT {
        return Err(BoardError::too_large(format!("text: {} bytes, at most {MAX_TEXT}", text.len())));
    }
    Ok(())
}

pub(crate) fn check_refs(refs: &[Ref]) -> Result<()> {
    if refs.len() > MAX_REFS {
        return Err(BoardError::too_large(format!("refs: {}, at most {MAX_REFS}", refs.len())));
    }
    if let Some((i, _)) = refs.iter().enumerate().find(|(_, r)| r.kind.is_empty() || r.value.is_empty()) {
        return Err(BoardError::field(format!("refs[{i}]: a kind and a value")));
    }
    Ok(())
}

pub(crate) fn check_to(to: &[Actor]) -> Result<()> {
    if to.len() > MAX_TO {
        return Err(BoardError::too_large(format!("to: {} actors, at most {MAX_TO}", to.len())));
    }
    Ok(())
}

fn key_ok(k: &str) -> bool {
    let b = k.as_bytes();
    !b.is_empty()
        && k.len() <= MAX_LABEL_KEY
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'/' | b'-'))
}

fn check_label_key(k: &str) -> Result<()> {
    if !key_ok(k) {
        return Err(BoardError::invalid("label", format!("label key {k:?}: [a-z0-9][a-z0-9._/-]*, at most 64 bytes")));
    }
    Ok(())
}

/// Check labels a client sets: keys, values, not reserved.
pub(crate) fn check_client_labels(set: &BTreeMap<String, String>, remove: &[String]) -> Result<()> {
    for k in set.keys().chain(remove.iter()) {
        check_label_key(k)?;
        if k.starts_with(RESERVED_LABEL_PREFIX) {
            return Err(BoardError::invalid("reserved-label", format!("label {k:?}: the {RESERVED_LABEL_PREFIX} prefix is the board's own")));
        }
    }
    for (k, v) in set {
        if v.len() > MAX_LABEL_VALUE || v.contains(['\n', '\r']) {
            return Err(BoardError::invalid("label", format!("label {k}: a value is at most {MAX_LABEL_VALUE} bytes, without line breaks")));
        }
    }
    Ok(())
}

/// The key of the n-th entry of a seq index.
type SeqKey<'a> = Box<dyn Fn(u64) -> String + 'a>;

/// The first index in `1..=n` (or `lo..=hi`) whose entry's event position is at or after `seq`; `hi + 1` if none.
pub(crate) fn first_at_or_after(rd: &mut dyn Rd, table: &str, key: &dyn Fn(u64) -> String, lo: u64, hi: u64, seq: u64) -> Result<u64> {
    let (mut lo, mut hi) = (lo, hi + 1);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let e: SeqEntry = get_json(rd, table, &key(mid))?.ok_or_else(|| BoardError::internal(format!("{table}: no entry {mid}")))?;
        if e.eseq >= seq {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(lo)
}

impl Board {
    pub(crate) fn item_key(&self, id: &str) -> String {
        self.key(&[id])
    }

    pub(crate) fn load(&self, rd: &mut dyn Rd, id: &str) -> Result<StoredItem> {
        if id.is_empty() || id.contains('|') {
            return Err(BoardError::not_found("item", format!("no item {id:?}")));
        }
        let mut s = get_json::<StoredItem>(rd, ITEM, &self.item_key(id))?.ok_or_else(|| BoardError::not_found("item", format!("no item {id} on this board")))?;
        if s.item.short_key.is_empty() {
            // Stored before keys (§15.1): the key is its channel and seq all the same.
            s.item.short_key = crate::keys::key_of(&s.item.channel, s.item.seq);
        }
        // A task's claim as of now (§6.3): its lease, not the claim stored with the item.
        self.refresh_claim(rd, &mut s.item)?;
        Ok(s)
    }

    /// Load an item that is not a tombstone.
    fn load_live(&self, rd: &mut dyn Rd, id: &str) -> Result<StoredItem> {
        let s = self.load(rd, id)?;
        if s.item.deleted {
            return Err(BoardError::not_found("deleted", format!("item {id} was deleted")));
        }
        Ok(s)
    }

    /// Store an item, its filter indexes kept with it ([`crate::filter`]).
    pub(crate) fn save(&self, ctx: &mut Ctx, s: &StoredItem) -> Result<()> {
        let old = get_json::<StoredItem>(ctx, ITEM, &self.item_key(&s.item.id))?;
        self.reindex(ctx, old.as_ref().map(|o| &o.item), s)?;
        ctx.put(ITEM, &self.item_key(&s.item.id), s)
    }

    /// A cursor or an item id, as a cursor of this board (§8.3).
    pub(crate) fn resolve_cursor(&self, rd: &mut dyn Rd, s: &str) -> Result<Cursor> {
        if let Some(c) = Cursor::parse(s, self.inner.tag) {
            let c = c?;
            return if self.issued(rd, &c)? { Ok(c) } else { Err(BoardError::invalid("cursor", format!("{s:?} is not a cursor this board made"))) };
        }
        // A short key names its item as its id does (§15.1); one that names no item is no cursor either.
        let id = match crate::keys::parse_key(s) {
            Some((ch, seq)) => get_json::<SeqEntry>(rd, CSEQ, &self.cseq_key(ch, seq))?.map(|e| e.id).unwrap_or_default(),
            None => s.to_string(),
        };
        match self.load(rd, &id) {
            Ok(item) => Ok(item.cursor(self.inner.tag)),
            Err(e) if e.code == Code::NotFound => Err(BoardError::invalid("cursor", format!("{s:?} is neither a cursor nor an item id of this board"))),
            Err(e) => Err(e),
        }
    }

    /// Whether the board can have made `c` (§8.3): a position no further than the log's end, and between the event
    /// before it and the one after it (where those are still in the log and this read can see them).
    fn issued(&self, rd: &mut dyn Rd, c: &Cursor) -> Result<bool> {
        let (head, last_seq) = rd.log_head(&self.inner.stream)?;
        if c.seq > last_seq + 1 || c.revision > head + 1 {
            return Ok(false);
        }
        let around = match rd.stream_revisions(&self.inner.stream, c.seq.saturating_sub(1).max(1), 2)? {
            Some(a) => a,
            None => return Ok(true),
        };
        Ok(around.iter().all(|&(seq, rev)| if seq < c.seq { rev <= c.revision } else { rev >= c.revision }))
    }

    fn channel_rec(&self, rd: &mut dyn Rd, c: &str) -> Result<Option<ChannelRec>> {
        get_json(rd, CHANNEL, &self.key(&[c]))
    }

    pub(crate) fn thread_rec(&self, rd: &mut dyn Rd, channel: &str, thread: &str) -> Result<ThreadRec> {
        get_json(rd, THREAD, &self.key(&[channel, thread]))?.ok_or_else(|| BoardError::internal(format!("thread {thread} has no record")))
    }

    fn cseq_key(&self, channel: &str, seq: u64) -> String {
        self.key(&[channel, &num(seq)])
    }

    pub(crate) fn tseq_key(&self, thread: &str, n: u64) -> String {
        self.key(&[thread, &num(n)])
    }

    /// Items of a seq index from `from` (inclusive) to `to` (exclusive).
    fn items_in(&self, rd: &mut dyn Rd, table: &str, key: &dyn Fn(u64) -> String, from: u64, to: u64) -> Result<Vec<Item>> {
        let mut out = vec![];
        for n in from..to {
            let e: SeqEntry = get_json(rd, table, &key(n))?.ok_or_else(|| BoardError::internal(format!("{table}: no entry {n}")))?;
            out.push(self.load(rd, &e.id)?.item);
        }
        Ok(out)
    }

    /// The `after` condition: the ids of the items of a seq index posted since `cursor` (the last [`MAX_NEWER`]).
    #[allow(clippy::too_many_arguments)]
    fn newer_since(&self, rd: &mut dyn Rd, table: &str, key: &dyn Fn(u64) -> String, lo: u64, hi: u64, last_eseq: u64, cursor: &Cursor) -> Result<Vec<String>> {
        if hi < lo || !cursor.admits(last_eseq) {
            return Ok(vec![]);
        }
        let first = first_at_or_after(rd, table, key, lo, hi, cursor.seq)?;
        let from = first.max((hi + 1).saturating_sub(MAX_NEWER as u64));
        let mut ids = vec![];
        for n in from..=hi {
            let e: SeqEntry = get_json(rd, table, &key(n))?.ok_or_else(|| BoardError::internal(format!("{table}: no entry {n}")))?;
            ids.push(e.id);
        }
        Ok(ids)
    }

    fn conflict_newer(ids: Vec<String>, what: &str) -> BoardError {
        BoardError::conflict("newer", format!("{} items were posted in the {what} since the cursor; read them, then post again", ids.len())).with(|d| d.newer = ids)
    }

    /// Write a new item into `channel` (a root when `parent` is None): seq, indexes, thread, channel, events.
    pub(crate) fn insert(&self, ctx: &mut Ctx, mut item: Item, parent: Option<&StoredItem>) -> Result<Posted> {
        let c = item.channel.clone();
        let (mut rec, created) = match self.channel_rec(ctx, &c)? {
            Some(r) => (r, false),
            None => (ChannelRec { name: c.clone(), last_seq: 0, created_rev: ctx.revision(), last_rev: 0, last_eseq: 0 }, true),
        };
        if created {
            ctx.emit(types::CHANNEL_CREATED, Some(&format!("channel/{c}")), Some(&c), None, None, serde_json::json!({ "channel": c }))?;
        }
        item.seq = rec.last_seq + 1;
        item.short_key = crate::keys::key_of(&c, item.seq);
        let eseq = ctx.emit(types::ITEM_POSTED, Some(&item.id), Some(&c), Some(&item.thread), None, serde_json::to_value(&item).expect("items serialise"))?;
        rec.last_seq = item.seq;
        rec.last_rev = ctx.revision();
        rec.last_eseq = eseq;
        ctx.put(CHANNEL, &self.key(&[&c]), &rec)?;
        ctx.put(CSEQ, &self.cseq_key(&c, item.seq), &SeqEntry { id: item.id.clone(), eseq, author: None })?;
        let tkey = self.key(&[&c, &item.thread]);
        let trec = match parent {
            None => ThreadRec { root: item.id.clone(), replies: 0, last: item.id.clone(), last_eseq: eseq },
            Some(_) => {
                let mut t = self.thread_rec(ctx, &c, &item.thread)?;
                t.replies += 1;
                t.last = item.id.clone();
                t.last_eseq = eseq;
                t
            }
        };
        ctx.put(TSEQ, &self.tseq_key(&item.thread, trec.replies), &SeqEntry { id: item.id.clone(), eseq, author: Some(crate::inbox::actor_key(&item.author)) })?;
        ctx.put(THREAD, &tkey, &trec)?;
        let stored = StoredItem { item, posted_rev: ctx.revision(), posted_seq: eseq };
        self.save(ctx, &stored)?;
        ctx.meter(crate::meter::ITEMS_WRITTEN, 1);
        ctx.meter(crate::meter::BYTES_STORED, bytes_of(&stored.item));
        crate::part::each(|p| p.after_post(ctx, &stored.item, parent.map(|p| &p.item)))?;
        crate::inbox::threads::item_posted(ctx, &stored.item)?;
        let deliveries = crate::inbox::item_posted(ctx, &stored.item, parent.map(|p| &p.item))?;
        let item = self.load(ctx, &stored.item.id)?.item;
        Ok(Posted { item, channel_created: created, duplicate: false, deliveries })
    }

    #[allow(clippy::too_many_arguments)]
    fn new_item(&self, ctx: &Ctx, channel: &str, thread: Option<&str>, reply_to: Option<&str>, kind: &str, title: &str, text: &str, to: &[Actor], labels: &BTreeMap<String, String>, data: &[DataBlock], refs: &[Ref]) -> Item {
        let mut item = Item::message(crate::ids::new_id(ctx.now_ms()), channel, thread, reply_to, ctx.caller.actor(), self.tier_of(ctx.caller), kind, ctx.revision(), ctx.now_ms());
        item.to = to.to_vec();
        item.title = title.to_string();
        item.text = text.to_string();
        item.labels = labels.clone();
        item.data = data.to_vec();
        item.refs = refs.to_vec();
        item
    }

    fn idem(op: &str, opts: &WriteOptions, req: &impl Serialize) -> Option<Idem> {
        opts.idempotency_key.as_ref().map(|k| Idem { key: k.clone(), digest: crate::store::digest(op, &(req, opts)) })
    }

    /// Post a new thread in a channel, creating the channel by its first post (§2.2, `Post`). Needs `post`.
    pub fn post(&self, caller: &Caller, p: &Post, opts: &WriteOptions) -> Result<(Posted, Header)> {
        channel::parse(&p.channel)?;
        let kind = message_kind_of(&p.message_kind)?;
        let answers = crate::inbox::answered_by(&self.inner.config.inbox.requests, kind);
        if !answers.is_empty() {
            return Err(BoardError::invalid("kind", format!("{kind} is only a reply (to a {})", answers.join(" or a "))));
        }
        check_text(&p.title, &p.text)?;
        check_refs(&p.refs)?;
        check_to(&p.to)?;
        check_client_labels(&p.labels, &[])?;
        if p.labels.len() > MAX_LABELS {
            return Err(BoardError::too_large(format!("labels: {}, at most {MAX_LABELS}", p.labels.len())));
        }
        self.write(caller, Self::idem("post", opts, p), |ctx| {
            self.check(ctx, caller, Some(&p.channel), Verb::Post)?;
            self.check_blocks(ctx, &p.data)?;
            if let Some(a) = &opts.after {
                let cur = self.resolve_cursor(ctx, a)?;
                if let Some(rec) = self.channel_rec(ctx, &p.channel)? {
                    let ch = p.channel.clone();
                    let ids = self.newer_since(ctx, CSEQ, &|n| self.cseq_key(&ch, n), 1, rec.last_seq, rec.last_eseq, &cur)?;
                    if !ids.is_empty() {
                        return Err(Self::conflict_newer(ids, "channel"));
                    }
                }
            }
            let refs = self.resolve_refs(ctx, caller, &p.refs)?;
            let mut item = self.new_item(ctx, &p.channel, None, None, kind, &p.title, &p.text, &p.to, &p.labels, &p.data, &refs);
            if let Some(first) = crate::inbox::before_post(ctx, &mut item, None, opts.caused_by.as_deref())? {
                return Ok(Outcome::Unchanged(Posted { item: first, channel_created: false, duplicate: true, deliveries: vec![] }));
            }
            Ok(Outcome::Changed(self.insert(ctx, item, None)?))
        })
    }

    /// Reply in the thread of `reply_to` (§2.3, `Reply`). Needs `post` on the thread's channel.
    pub fn reply(&self, caller: &Caller, r: &Reply, opts: &WriteOptions) -> Result<(Posted, Header)> {
        let kind = message_kind_of(&r.message_kind)?;
        check_text(&r.title, &r.text)?;
        check_refs(&r.refs)?;
        check_to(&r.to)?;
        check_client_labels(&r.labels, &[])?;
        if r.labels.len() > MAX_LABELS {
            return Err(BoardError::too_large(format!("labels: {}, at most {MAX_LABELS}", r.labels.len())));
        }
        self.write(caller, Self::idem("reply", opts, r), |ctx| {
            let reply_to = self.resolve_id(ctx, caller, &r.reply_to)?;
            let parent = self.load(ctx, &reply_to)?;
            let c = parent.item.channel.clone();
            self.check(ctx, caller, Some(&c), Verb::Post)?;
            let requests = &self.inner.config.inbox.requests;
            let need = crate::inbox::answered_by(requests, kind);
            if !need.is_empty() && !crate::inbox::answers(requests, &parent.item, Some(kind)) {
                return Err(BoardError::invalid("kind", format!("{kind} is only a reply to a {}; {} is not one", need.join(" or a "), r.reply_to)));
            }
            self.check_blocks(ctx, &r.data)?;
            let thread = parent.item.thread.clone();
            crate::part::each(|p| p.before_reply(ctx, &thread, r.claim_token))?; // part-slot
            if let Some(a) = &opts.after {
                let cur = self.resolve_cursor(ctx, a)?;
                let t = self.thread_rec(ctx, &c, &thread)?;
                let th = thread.clone();
                let ids = self.newer_since(ctx, TSEQ, &|n| self.tseq_key(&th, n), 0, t.replies, t.last_eseq, &cur)?;
                if !ids.is_empty() {
                    return Err(Self::conflict_newer(ids, "thread"));
                }
            }
            let refs = self.resolve_refs(ctx, caller, &r.refs)?;
            let mut item = self.new_item(ctx, &c, Some(&thread), Some(&reply_to), kind, &r.title, &r.text, &r.to, &r.labels, &r.data, &refs);
            if let Some(first) = crate::inbox::before_post(ctx, &mut item, Some(&parent.item), opts.caused_by.as_deref())? {
                return Ok(Outcome::Unchanged(Posted { item: first, channel_created: false, duplicate: true, deliveries: vec![] }));
            }
            Ok(Outcome::Changed(self.insert(ctx, item, Some(&parent))?))
        })
    }

    fn check_if_revision(s: &StoredItem, opts: &WriteOptions) -> Result<()> {
        match opts.if_revision {
            Some(r) if r != s.item.revision => Err(BoardError::conflict("revision", format!("item {} is at revision {}, not {r}", s.item.id, s.item.revision)).with(|d| d.current_revision = Some(s.item.revision))),
            _ => Ok(()),
        }
    }

    /// Its author with `post`, or anyone with `manage` (§3.4).
    fn check_author_or_manage(&self, ctx: &mut Ctx, caller: &Caller, s: &StoredItem) -> Result<()> {
        if s.item.author == caller.actor() {
            self.check(ctx, caller, Some(&s.item.channel), Verb::Post)
        } else {
            self.check(ctx, caller, Some(&s.item.channel), Verb::Manage)
        }
    }

    /// Change an item's title, text, data, refs or `to` (§3.4, `Edit`).
    pub fn edit(&self, caller: &Caller, id: &str, e: &Edit, opts: &WriteOptions) -> Result<(Item, Header)> {
        if let Some(t) = &e.title {
            check_text(t, "")?;
        }
        if let Some(t) = &e.text {
            check_text("", t)?;
        }
        if let Some(r) = &e.refs {
            check_refs(r)?;
        }
        if let Some(t) = &e.to {
            check_to(t)?;
        }
        self.write(caller, Self::idem("edit", opts, &(id, e)), |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_live(ctx, id)?;
            self.check_author_or_manage(ctx, caller, &s)?;
            Self::check_if_revision(&s, opts)?;
            crate::part::each(|p| p.before_change(&s.item))?;
            let refs = e.refs.as_ref().map(|r| self.resolve_refs(ctx, caller, r)).transpose()?;
            let before = s.item.clone();
            let i = &mut s.item;
            if let Some(t) = &e.title {
                i.title = t.clone();
            }
            if let Some(t) = &e.text {
                i.text = t.clone();
            }
            if let Some(d) = &e.data {
                i.data = d.clone();
            }
            if let Some(r) = refs {
                i.refs = r;
            }
            if let Some(t) = &e.to {
                i.to = t.clone();
            }
            if *i == before {
                return Ok(Outcome::Unchanged(s.item));
            }
            if e.data.is_some() {
                self.check_blocks(ctx, &s.item.data)?;
            }
            let grown = bytes_of(&s.item).saturating_sub(bytes_of(&before));
            s.item.revision = ctx.revision();
            s.item.edited_at = Some(ctx.now_ms());
            self.save_and_emit(ctx, &s, types::ITEM_EDITED)?;
            ctx.meter(crate::meter::BYTES_STORED, grown);
            Ok(Outcome::Changed(s.item))
        })
    }

    pub(crate) fn save_and_emit(&self, ctx: &mut Ctx, s: &StoredItem, ty: &str) -> Result<()> {
        self.save(ctx, s)?;
        let i = &s.item;
        ctx.emit(ty, Some(&i.id), Some(&i.channel), Some(&i.thread), None, serde_json::to_value(i).expect("items serialise"))?;
        Ok(())
    }

    /// Delete an item, leaving a tombstone (§3.4, `Delete`). A part may refuse it (a task: `wrong-state`, cancel it).
    pub fn delete(&self, caller: &Caller, id: &str, opts: &WriteOptions) -> Result<(Item, Header)> {
        self.write(caller, Self::idem("delete", opts, &id), |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_live(ctx, id)?;
            self.check_author_or_manage(ctx, caller, &s)?;
            Self::check_if_revision(&s, opts)?;
            crate::part::each(|p| p.before_delete(&s.item))?;
            let i = &mut s.item;
            i.title.clear();
            i.text.clear();
            i.data.clear();
            i.refs.clear();
            i.deleted = true;
            i.revision = ctx.revision();
            i.edited_at = Some(ctx.now_ms());
            self.save_and_emit(ctx, &s, types::ITEM_DELETED)?;
            Ok(Outcome::Changed(s.item))
        })
    }

    /// Add (`add`) or remove one reaction of the caller's (§3.4, `React`). Needs `post`. Wakes nobody.
    pub fn react(&self, caller: &Caller, id: &str, reaction: &str, add: bool) -> Result<(Item, Header)> {
        if reaction.is_empty() || reaction.len() > MAX_REACTION || reaction.chars().any(char::is_whitespace) {
            return Err(BoardError::field(format!("reaction {reaction:?}: 1 to {MAX_REACTION} bytes, no spaces")));
        }
        self.write(caller, None, |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_live(ctx, id)?;
            self.check(ctx, caller, Some(&s.item.channel), Verb::Post)?;
            let me = caller.actor();
            let rs = &mut s.item.reactions;
            let pos = rs.iter().position(|r| r.reaction == reaction);
            let changed = match (pos, add) {
                (Some(p), true) if !rs[p].actors.contains(&me) => {
                    rs[p].actors.push(me);
                    true
                }
                (None, true) => {
                    rs.push(Reaction { reaction: reaction.to_string(), actors: vec![me] });
                    true
                }
                (Some(p), false) if rs[p].actors.contains(&me) => {
                    rs[p].actors.retain(|a| *a != me);
                    if rs[p].actors.is_empty() {
                        rs.remove(p);
                    }
                    true
                }
                _ => false,
            };
            if !changed {
                return Ok(Outcome::Unchanged(s.item));
            }
            s.item.revision = ctx.revision();
            self.save_and_emit(ctx, &s, types::ITEM_REACTED)?;
            Ok(Outcome::Changed(s.item))
        })
    }

    /// Set and remove labels in one write, as a compare-and-set when it carries expectations (§3.5, `Label`).
    pub fn label(&self, caller: &Caller, id: &str, change: &LabelChange, opts: &WriteOptions) -> Result<(Item, Header)> {
        check_client_labels(&change.set, &change.remove)?;
        for e in &change.expect {
            check_label_key(&e.key)?;
        }
        self.write(caller, Self::idem("label", opts, &(id, change)), |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_live(ctx, id)?;
            self.check(ctx, caller, Some(&s.item.channel), Verb::Label)?;
            Self::check_if_revision(&s, opts)?;
            let failed: Vec<&LabelExpectation> = change.expect.iter().filter(|e| s.item.labels.get(&e.key) != e.value.as_ref()).collect();
            if !failed.is_empty() {
                let current: BTreeMap<String, String> = change.expect.iter().filter_map(|e| s.item.labels.get(&e.key).map(|v| (e.key.clone(), v.clone()))).collect();
                let keys: Vec<&str> = failed.iter().map(|e| e.key.as_str()).collect();
                return Err(BoardError::conflict("label-mismatch", format!("the labels {} are not as expected", keys.join(", "))).with(|d| d.labels = current));
            }
            crate::part::each(|p| p.before_change(&s.item))?;
            let before = s.item.labels.clone();
            for k in &change.remove {
                s.item.labels.remove(k);
            }
            for (k, v) in &change.set {
                s.item.labels.insert(k.clone(), v.clone());
            }
            if s.item.labels == before {
                return Ok(Outcome::Unchanged(s.item));
            }
            if s.item.labels.len() > MAX_LABELS {
                return Err(BoardError::too_large(format!("labels: {} after the change, at most {MAX_LABELS}", s.item.labels.len())));
            }
            s.item.revision = ctx.revision();
            self.save_and_emit(ctx, &s, types::ITEM_LABELED)?;
            Ok(Outcome::Changed(s.item))
        })
    }

    /// One item (needs `read` on its channel). Tombstones are returned with `deleted` true.
    pub fn get(&self, caller: &Caller, id: &str) -> Result<(Item, Header)> {
        let (item, snap) = self
            .snapshot(|rd| {
                let id = self.resolve_id(rd, caller, id)?;
                let s = self.load(rd, &id)?;
                self.check(rd, caller, Some(&s.item.channel), Verb::Read)?;
                Ok(s.item)
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok((item, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }

    /// The items of a channel or a thread in seq order (§8.6, `Read`), as one snapshot. Tombstones are included.
    pub fn read(&self, caller: &Caller, req: &ReadRequest) -> Result<ReadAnswer> {
        let limit = match req.limit {
            0 => DEFAULT_READ_LIMIT,
            // Clamped, never refused (§4.3).
            n => n.min(MAX_READ_LIMIT),
        };
        if req.after.is_some() && req.before.is_some() {
            return Err(BoardError::field("after and before: give one"));
        }
        if req.from_start && (req.after.is_some() || req.before.is_some()) {
            return Err(BoardError::field("from_start: only without after and before"));
        }
        if let Scope::Channel(c) = &req.scope {
            channel::parse(c)?;
        }
        req.filter.check()?;
        let resolved;
        let req = match self.filter_refs_now(caller, &req.filter)? {
            Some(filter) => {
                resolved = ReadRequest { filter, ..req.clone() };
                &resolved
            }
            None => req,
        };
        let ((items, more), snap) = self
            .snapshot(|rd| {
                if !req.filter.is_empty() {
                    return self.read_filtered(rd, caller, req, limit);
                }
                let (table, key, lo, hi) = self.read_scope(rd, caller, &req.scope)?;
                let (from, to, more) = if let Some(a) = &req.after {
                    let c = self.resolve_cursor(rd, a)?;
                    let first = first_at_or_after(rd, table, &*key, lo, hi, c.seq)?;
                    let to = (first + limit as u64).min(hi + 1);
                    (first, to, to <= hi)
                } else if let Some(b) = &req.before {
                    let c = self.resolve_cursor(rd, b)?;
                    // Before an item id: before the item itself, not the position after it.
                    let seq = if Cursor::parse(b, self.inner.tag).is_none() { c.seq.saturating_sub(1) } else { c.seq };
                    let first = first_at_or_after(rd, table, &*key, lo, hi, seq)?;
                    let from = first.saturating_sub(limit as u64).max(lo);
                    (from, first, from > lo)
                } else if req.from_start {
                    // From the start: the oldest `limit`.
                    let to = (lo + limit as u64).min(hi + 1);
                    (lo, to, to <= hi)
                } else {
                    // Neither: the newest `limit` (§8.6).
                    let from = (hi + 1).saturating_sub(limit as u64).max(lo);
                    (from, hi + 1, from > lo)
                };
                Ok((self.items_in(rd, table, &*key, from, to)?, more))
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok(ReadAnswer { items, more, header: Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false } })
    }

    /// The seq index `Read` reads: its table, key, and first and last entry.
    fn read_scope(&self, rd: &mut dyn Rd, caller: &Caller, scope: &Scope) -> Result<(&'static str, SeqKey<'_>, u64, u64)> {
        Ok(match scope {
            Scope::Channel(c) => {
                self.check(rd, caller, Some(c), Verb::Read)?;
                let rec = self.channel_rec(rd, c)?.ok_or_else(|| BoardError::not_found("channel", format!("no channel {c}: nothing was posted in it")))?;
                let c = c.clone();
                (CSEQ, Box::new(move |n| self.cseq_key(&c, n)), 1, rec.last_seq)
            }
            Scope::Thread(t) => {
                let t = &self.resolve_id(rd, caller, t)?;
                let root = self.load(rd, t)?;
                if !root.item.is_root() {
                    return Err(BoardError::not_found("item", format!("{t} is not a thread (it is a reply in {})", root.item.thread)));
                }
                self.check(rd, caller, Some(&root.item.channel), Verb::Read)?;
                let rec = self.thread_rec(rd, &root.item.channel, t)?;
                let t = t.clone();
                (TSEQ, Box::new(move |n| self.tseq_key(&t, n)), 0, rec.replies)
            }
        })
    }

    /// `Read` with a filter: the matching items, walked from where the request starts in its direction until `limit`
    /// of them (and one more, for `more`), from a filter index when one applies, else from the seq index.
    fn read_filtered(&self, rd: &mut dyn Rd, caller: &Caller, req: &ReadRequest, limit: usize) -> Result<(Vec<Item>, bool)> {
        let (table, key, lo, hi) = self.read_scope(rd, caller, &req.scope)?;
        // The event position the walk starts at, and its direction: forward from the first entry at or after it, or
        // backward from the last entry before it.
        let (at, forward) = if let Some(a) = &req.after {
            (self.resolve_cursor(rd, a)?.seq, true)
        } else if let Some(b) = &req.before {
            let c = self.resolve_cursor(rd, b)?;
            (if Cursor::parse(b, self.inner.tag).is_none() { c.seq.saturating_sub(1) } else { c.seq }, false)
        } else if req.from_start {
            (0, true)
        } else {
            (u64::MAX, false)
        };
        let listed = match &req.scope {
            Scope::Channel(c) => self.candidates(rd, c, &req.filter)?,
            Scope::Thread(_) => None,
        };
        // The walk: the candidates' ids, or the seq index's positions (read one at a time, so a walk that fills its
        // page early reads no further).
        enum Walk {
            Ids(std::vec::IntoIter<String>),
            Seq(Box<dyn Iterator<Item = u64>>),
        }
        let mut walk = match listed {
            Some(cands) => {
                let split = cands.partition_point(|c| c.eseq < at);
                let ids: Vec<String> = if forward { cands[split..].iter().map(|c| c.id.clone()).collect() } else { cands[..split].iter().rev().map(|c| c.id.clone()).collect() };
                Walk::Ids(ids.into_iter())
            }
            None => {
                let first = match at {
                    0 => lo,
                    u64::MAX => hi + 1,
                    at => first_at_or_after(rd, table, &*key, lo, hi, at)?,
                };
                Walk::Seq(if forward { Box::new(first..=hi) } else { Box::new((lo..first).rev()) })
            }
        };
        let mut out = vec![];
        let mut more = false;
        loop {
            let id = match &mut walk {
                Walk::Ids(it) => match it.next() {
                    Some(id) => id,
                    None => break,
                },
                Walk::Seq(it) => match it.next() {
                    Some(n) => get_json::<SeqEntry>(rd, table, &key(n))?.ok_or_else(|| BoardError::internal(format!("{table}: no entry {n}")))?.id,
                    None => break,
                },
            };
            let item = self.load(rd, &id)?.item;
            if !req.filter.matches(&item) {
                continue;
            }
            if out.len() == limit {
                more = true;
                break;
            }
            out.push(item);
        }
        if !forward {
            out.reverse();
        }
        Ok((out, more))
    }

    /// A channel's threads, newest activity first, each with its root, reply count, last item and task state
    /// (§8.6, `Threads`): the first `limit` of them. [`Board::threads_page`] pages.
    pub fn threads(&self, caller: &Caller, channel: &str, limit: usize) -> Result<(Vec<ThreadInfo>, Header)> {
        let a = self.threads_page(caller, &ThreadsRequest::new(channel).limit(limit))?;
        Ok((a.threads, a.header))
    }

    /// A page of a channel's threads, newest activity first (§8.6, `Threads`). A thread's activity is its last item;
    /// `before` (a cursor, or an item id: before that item) keeps the threads whose last item was posted before it,
    /// and the answer's `next` continues after the page. A thread with new activity between two pages moves to the
    /// front: a client that pages also follows the log from the first page's cursor.
    pub fn threads_page(&self, caller: &Caller, req: &ThreadsRequest) -> Result<ThreadsAnswer> {
        let channel = req.channel.as_str();
        channel::parse(channel)?;
        let limit = if req.limit == 0 { DEFAULT_READ_LIMIT } else { req.limit.min(MAX_READ_LIMIT) };
        req.filter.check()?;
        let resolved;
        let req = match self.filter_refs_now(caller, &req.filter)? {
            Some(filter) => {
                resolved = ThreadsRequest { filter, ..req.clone() };
                &resolved
            }
            None => req,
        };
        let ((out, more, next), snap) = self
            .snapshot(|rd| {
                self.check(rd, caller, Some(channel), Verb::Read)?;
                if self.channel_rec(rd, channel)?.is_none() {
                    return Err(BoardError::not_found("channel", format!("no channel {channel}: nothing was posted in it")));
                }
                // The event seq every kept thread's last item is before.
                let below = match &req.before {
                    None => u64::MAX,
                    Some(b) => {
                        let c = self.resolve_cursor(rd, b)?;
                        // Before an item id: before the item itself, not the position after it.
                        if Cursor::parse(b, self.inner.tag).is_none() { c.seq.saturating_sub(1) } else { c.seq }
                    }
                };
                // Every thread of the channel, or those whose root a filter index offers.
                let mut recs: Vec<ThreadRec> = match self.candidates(rd, channel, &req.filter)? {
                    Some(cands) => {
                        let mut recs = vec![];
                        for c in cands.iter().filter(|c| c.is_root()) {
                            recs.extend(get_json::<ThreadRec>(rd, THREAD, &self.key(&[channel, &c.id]))?);
                        }
                        recs
                    }
                    None => scan_json::<ThreadRec>(rd, THREAD, &self.prefix(&[channel]))?.into_iter().map(|(_, r)| r).collect(),
                };
                recs.retain(|r| r.last_eseq < below);
                recs.sort_by_key(|r| std::cmp::Reverse(r.last_eseq));
                let filtered = !req.filter.is_empty() || crate::part::all().iter().any(|p| p.threads_filter(req));
                let mut kept = vec![];
                let mut more = false;
                for r in recs {
                    if filtered {
                        let root = self.load(rd, &r.root)?.item;
                        if !req.filter.matches(&root) || !crate::part::all().iter().all(|p| p.thread_admits(req, &root)) {
                            continue;
                        }
                    }
                    if kept.len() == limit {
                        more = true;
                        break;
                    }
                    kept.push(r);
                }
                let mut out = vec![];
                let mut next = None;
                let me = caller.actor();
                let inbox = self.inbox_rec(rd, &me)?;
                for r in kept {
                    let (info, last) = self.thread_info(rd, &inbox, &me, channel, &r)?;
                    if more {
                        // Just before the last item's event: the next page keeps what is older.
                        next = Some(Cursor::new(self.inner.tag, last.posted_rev, last.posted_seq));
                    }
                    out.push(info);
                }
                Ok((out, more, next))
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok(ThreadsAnswer { threads: out, more, next, header: Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false } })
    }

    /// The channels under a prefix (`dev/`; empty: all) the caller may read, by name (§8.6, `Channels`).
    pub fn channels(&self, caller: &Caller, prefix: &str) -> Result<(Vec<ChannelInfo>, Header)> {
        let (out, snap) = self
            .snapshot(|rd| {
                let grants = self.grants(rd)?;
                let me = caller.actor();
                let inbox = self.inbox_rec(rd, &me)?;
                let mut out = vec![];
                for (_, r) in scan_json::<ChannelRec>(rd, CHANNEL, &self.prefix(&[]))? {
                    if (!prefix.is_empty() && !channel::matches_filter(prefix, &r.name)) || self.check_with(&grants, caller, Some(&r.name), Verb::Read).is_err() {
                        continue;
                    }
                    let (unread, mentions) = self.unread_counts(rd, &inbox, &me, &r.name, r.last_seq)?;
                    out.push(ChannelInfo { name: r.name, last_seq: r.last_seq, created_revision: r.created_rev, last_revision: r.last_rev, unread: Some(unread), mentions: Some(mentions) });
                }
                Ok(out)
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok((out, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }
}
