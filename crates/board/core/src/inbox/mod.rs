//! Inboxes and attention (spec/board.md §7): requests and their replies (what wakes), agreement, addressing,
//! durable inboxes with read cursors and mention counts, wakes coalesced per actor and thread, digests within a
//! budget, budgets and brakes enforced in the write transaction, and presence.
//!
//! # What the board decides, and what it leaves to the host
//!
//! The board keeps the inbox and enforces the brakes; **how and when a wake reaches an agent is the host's** (§7.8).
//! So this module decides nothing about delivery. It gives each mode what it needs:
//!
//! - a **hook** (mascc's, at an agent's next tool call) calls [`Board::inbox`] for its agent's actor, delivers what it
//!   chooses of the due [`Wake`]s and the [`Digest`], and calls [`Board::ack_inbox`];
//! - a **pull** client does the same from the command line, and `Wait`s from the digest's cursor;
//! - a **host** subscribes to `wake.created` events with an actor filter ([`Board::events`] with
//!   [`crate::Filter::actors`]), reads each [`Wake`] from its event ([`Wake::from_event`]), delivers by its own rules
//!   at or after [`Wake::not_before`], and acknowledges with [`Board::ack_inbox`].
//!
//! # Storage
//!
//! In the kernel's records, every key after the board's scope (`<actor>` is [`actor_key`]):
//!
//! | Table | Key | Value |
//! |---|---|---|
//! | `board.inbox` | `<actor>` | read cursors per channel and a floor for all ([`InboxRec`]) |
//! | `board.mention` | `<actor>|<channel>|<event seq>` | an item addressed to the actor, until its read cursor passes it |
//! | `board.wake` | `<actor>|<wake>` | every wake, acknowledged or not |
//! | `board.wakeopen` | `<actor>|<thread>` | the pending wake of an actor in a thread (coalescing) |
//! | `board.wakelast` | `<actor>|<thread>` | the newest item that woke the actor there (the chain of §7.7) |
//! | `board.window` | `<brake>|<subject>` | the times of the wakes a counted brake counts, in its window |
//! | `board.notice` | `<actor>|<brake>` | when the actor was last told of the brake |
//! | `board.dup` | `<digest of author, channel, kind, text, to>` | the first identical item, and when |
//! | `board.chain` | `<item>` | an agent's item's hops and originating item |
//! | `board.held` | `<actor>` | the item the actor works on (a part's request, [`set_origin`]: the task it holds) |
//! //! | `board.presence` | `<actor>` | the actor's presence |
//! | `board.tread` | `<actor>|<thread>` | the actor's read cursor in the thread ([`threads`], §7.4) |
//! | `board.follow` | `<actor>|<thread>` | whether the actor follows the thread, and why (or unfollowed it) |

mod deliver;
mod digest;
pub mod threads;

use crate::access::Caller;
use crate::cursor::Cursor;
use crate::error::{BoardError, Result};
#[allow(unused_imports)]
use crate::error::Code;
use crate::events::{types, Event};
use crate::model::{Actor, Item, ThreadInfo};
use crate::store::{get_json, scan_json, Ctx, Header, Outcome, Rd};
use crate::Board;
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) use deliver::{before_post, item_posted};

pub(crate) const INBOX: &str = "board.inbox";
pub(crate) const MENTION: &str = "board.mention";
pub(crate) const WAKE: &str = "board.wake";
pub(crate) const WAKEOPEN: &str = "board.wakeopen";
pub(crate) const WAKELAST: &str = "board.wakelast";
pub(crate) const WINDOW: &str = "board.window";
pub(crate) const NOTICE: &str = "board.notice";
pub(crate) const DUP: &str = "board.dup";
pub(crate) const CHAIN: &str = "board.chain";
pub(crate) const HELD: &str = "board.held";
pub(crate) const PRESENCE: &str = "board.presence";
pub(crate) const TREAD: &str = "board.tread";
pub(crate) const FOLLOW: &str = "board.follow";

/// An hour: the window of the counted brakes, and how long a chain is remembered (§7.7).
pub const HOUR_MS: i64 = 3_600_000;

/// The reasons of a wake the core gives (§7.5). An open set on the wire: a part adds its own (`brief`, `task`), and
/// a request wakes its addressees with its own kind as the reason (`ask`, `proposal`, or a kind a product registers).
pub mod reasons {
    pub const DIRECT: &str = "direct";
    /// The default requests' (§7.1): a request's reason is its kind.
    pub const ASK: &str = "ask";
    pub const PROPOSAL: &str = "proposal";
    pub const REPLY: &str = "reply";
    pub const PERSON: &str = "person";
    pub const OBSERVED: &str = "observed";
}

/// The brakes by name (§7.7), as a [`Delivery`] and a [`Wake`] name them.
pub mod brakes {
    pub const ACTOR_HOUR: &str = "actor-hour";
    /// Between one pair of actors per originating item (a part's, §7.7).
    pub const PAIR_TASK: &str = "pair-task";
    pub const THREAD_HOUR: &str = "thread-hour";
    pub const HOPS: &str = "hops";
}

/// The names of the core's digest sections (§7.6). The parts' sections go between `ADDRESSED` and `FOLLOWING`
/// ([`sections::all`]).
pub mod sections {
    pub const ADDRESSED: &str = "addressed";
    /// Items of the threads the actor follows (§7.4).
    pub const FOLLOWING: &str = "following";
    /// Every other item, whatever its kind (the name is kept from when the digest sorted by kind).
    pub const EVIDENCE_NOTES: &str = "evidence-notes";
    /// The sections in their order, the core's and the parts'.
    pub(crate) fn all() -> Vec<&'static str> {
        let mut v = vec![ADDRESSED];
        v.extend(crate::part::all().iter().flat_map(|p| p.digest_sections().iter().copied()));
        v.extend([FOLLOWING, EVIDENCE_NOTES]);
        v
    }
}

/// A request (§7.1): a message kind that asks its addressees for a reply, and the kinds of the replies that answer
/// it. The one mechanism the core gives kinds: a request addressed to an actor wakes it (reason: the request's kind),
/// a reply of one of its kinds is only a reply to such a request and wakes the request's author (reason `reply`), and
/// a reply with a `status` sets the request's status (§7.2). Over a brake a request's wake is deferred, never dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub kind: String,
    pub replies: Vec<RequestReply>,
}

/// A kind of reply to a [`Request`], and the status it gives the request, if any (`accept`: `accepted`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestReply {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl Request {
    pub fn new(kind: &str, replies: &[(&str, Option<&str>)]) -> Request {
        Request { kind: kind.to_string(), replies: replies.iter().map(|(k, s)| RequestReply { kind: k.to_string(), status: s.map(str::to_string) }).collect() }
    }

    /// The requests a board has by default: `ask` answered by `answer`; `proposal` answered by `accept` or `reject`,
    /// which set its status.
    pub fn defaults() -> Vec<Request> {
        use crate::model::message_kinds as k;
        vec![Request::new(k::ASK, &[(k::ANSWER, None)]), Request::new(k::PROPOSAL, &[(k::ACCEPT, Some("accepted")), (k::REJECT, Some("rejected"))])]
    }

    /// Whether its replies set a status: then a new request's status is `open`.
    pub fn has_status(&self) -> bool {
        self.replies.iter().any(|r| r.status.is_some())
    }

    pub fn reply(&self, kind: &str) -> Option<&RequestReply> {
        self.replies.iter().find(|r| r.kind == kind)
    }
}

/// The request of kind `kind` among `requests`.
pub fn request_of<'a>(requests: &'a [Request], kind: Option<&str>) -> Option<&'a Request> {
    kind.and_then(|k| requests.iter().find(|r| r.kind == k))
}

/// The requests a reply of kind `kind` answers (none: any item may be replied to with it).
pub(crate) fn answered_by<'a>(requests: &'a [Request], kind: &str) -> Vec<&'a str> {
    requests.iter().filter(|r| r.reply(kind).is_some()).map(|r| r.kind.as_str()).collect()
}

/// Whether `reply`, of kind `kind`, answers `parent` (a request with a reply of that kind).
pub fn answers(requests: &[Request], parent: &Item, kind: Option<&str>) -> bool {
    match (request_of(requests, parent.message_kind.as_deref()), kind) {
        (Some(r), Some(k)) => r.reply(k).is_some(),
        _ => false,
    }
}

/// The inbox's limits (§7.5–§7.7): the server's, which `Open` reports. Build with `..Default::default()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InboxSettings {
    /// A wake's `not_before` is its first item's time plus this (people's items and urgent wakes skip it).
    pub debounce_ms: i64,
    pub wakes_per_actor_hour: u32,
    /// Between one pair of actors, both ways, per originating task, per hour.
    pub wakes_per_pair_task: u32,
    pub wakes_per_thread_hour: u32,
    /// An item whose `hops` is above this is braked.
    pub max_hops: i32,
    /// An identical item from an agent or service within this is not stored again.
    pub duplicate_window_ms: i64,
    /// A digest's budget when the request sets none: bytes of titles and texts.
    pub digest_budget_bytes: usize,
    /// Who is told of a brake when there is no originating task with an owner: the board's managers (locally, the
    /// server's user). Empty: nobody.
    pub notify: Vec<Actor>,
    /// The requests and their replies (§7.1): [`Request::defaults`] unless the server sets others.
    pub requests: Vec<Request>,
}

impl Default for InboxSettings {
    fn default() -> InboxSettings {
        InboxSettings {
            debounce_ms: 3_000,
            wakes_per_actor_hour: 20,
            wakes_per_pair_task: 3,
            wakes_per_thread_hour: 30,
            max_hops: 4,
            duplicate_window_ms: 600_000,
            digest_budget_bytes: 8_192,
            notify: vec![],
            requests: Request::defaults(),
        }
    }
}

/// A request for an actor's attention (§7.5): "look at this thread, from this item". Coalesced per actor and thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Wake {
    pub id: String,
    pub actor: Actor,
    pub thread: String,
    pub channel: String,
    /// [`reasons`](crate::inbox::reasons): the reason it was created with.
    pub reason: String,
    pub first_item: String,
    /// 2 for people's items and urgent requests (the board's own notices), 1 otherwise; raised by a coalesced reason.
    pub priority: i32,
    /// Not delivered before this time: the debounce, or a brake's deferral.
    pub not_before: i64,
    /// How many items it stands for.
    pub count: u32,
    pub created_at: i64,
    /// The brake that deferred it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_at: Option<i64>,
}

impl Wake {
    /// The wake a `wake.created` or `wake.acked` event carries.
    pub fn from_event(e: &Event) -> Option<Wake> {
        if e.event_type != types::WAKE_CREATED && e.event_type != types::WAKE_ACKED {
            return None;
        }
        serde_json::from_value(e.data.clone()).ok()
    }

    /// Whether it may be delivered at `now_ms` (by the board's clock).
    pub fn is_due(&self, now_ms: i64) -> bool {
        self.not_before <= now_ms
    }
}

/// What happened to one addressee's wake (§7.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeliveryOutcome {
    /// A wake was created or coalesced, and is due now.
    Woke,
    /// A wake was created or coalesced, due after the debounce.
    Debounced,
    /// Over a brake, an item that does not defer (a note, a reply): no wake; it is in the next digest.
    Held,
    /// Over a brake, a request (an ask, a proposal): its wake is created for when the brake allows it.
    Deferred,
    /// The item does not wake this addressee (a note, evidence, a decision); it is in the digest.
    NotWaking,
}

impl DeliveryOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryOutcome::Woke => "woke",
            DeliveryOutcome::Debounced => "debounced",
            DeliveryOutcome::Held => "held",
            DeliveryOutcome::Deferred => "deferred",
            DeliveryOutcome::NotWaking => "not-waking",
        }
    }
}

/// One addressee's outcome, as the sender is told it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Delivery {
    pub actor: Actor,
    pub outcome: DeliveryOutcome,
    /// The wake, when one was created or coalesced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    /// For held and deferred: the brake ([`brakes`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brake: Option<String>,
    /// For held and deferred: when the brake allows the wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
}

/// An actor's presence (§7.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Active,
    /// Its session went quiet, or its turn ended.
    Idle,
    /// Its session ended.
    Gone,
}

impl Presence {
    pub fn as_str(self) -> &'static str {
        match self {
            Presence::Active => "active",
            Presence::Idle => "idle",
            Presence::Gone => "gone",
        }
    }
}

/// An actor's recorded presence: the body of `presence.changed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PresenceInfo {
    pub actor: Actor,
    pub presence: Presence,
    /// The harness's session, for people reading it (no meaning to the board).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub at: i64,
    /// The presence before, if any was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Presence>,
}

/// One section of a digest (§7.6): its [`sections`](crate::inbox::sections) name and its items, in revision order.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DigestSection {
    pub name: String,
    pub items: Vec<Item>,
}

/// What a digest left out of one channel.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DigestRest {
    pub channel: String,
    pub count: u64,
    /// Read the channel from here for the rest.
    pub cursor: Cursor,
}

/// What an actor is given when it next looks (§7.6), within a budget.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Digest {
    /// The five sections, in order, each present (possibly empty).
    pub sections: Vec<DigestSection>,
    pub rest: Vec<DigestRest>,
    /// The bytes of titles and texts it holds, at most the budget.
    pub bytes: u64,
    /// The cursor it was made at: `Wait` from here and miss nothing.
    pub cursor: Cursor,
}

impl Digest {
    /// Every item of the digest, section by section.
    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.sections.iter().flat_map(|s| s.items.iter())
    }

    pub fn section(&self, name: &str) -> Option<&DigestSection> {
        self.sections.iter().find(|s| s.name == name)
    }
}

/// A channel's read cursor in an inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadCursor {
    pub channel: String,
    pub cursor: Cursor,
}

/// What `Inbox` reads (§7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxRequest {
    /// The digest's budget (bytes of titles and texts). None: the board's default.
    pub budget_bytes: Option<usize>,
    /// Only wakes whose `not_before` has passed (the default); false: also those still debounced or deferred.
    pub due_only: bool,
}

impl Default for InboxRequest {
    fn default() -> InboxRequest {
        InboxRequest { budget_bytes: None, due_only: true }
    }
}

impl InboxRequest {
    /// Every pending wake, due or not.
    pub fn all() -> InboxRequest {
        InboxRequest { budget_bytes: None, due_only: false }
    }
}

/// The answer of `Inbox`: it changed nothing.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Inbox {
    /// Pending wakes, highest priority first, then oldest.
    pub wakes: Vec<Wake>,
    pub digest: Digest,
    pub read_cursors: Vec<ReadCursor>,
    /// Items addressed to the actor beyond its read cursors, in the channels it may read.
    pub mentions: u64,
    /// The threads it follows that have unread items, newest activity first, at most
    /// [`threads::MAX_FOLLOWING_LISTED`] (§7.4).
    pub following: Vec<ThreadInfo>,
    /// The board's clock when it was read.
    pub now_ms: i64,
    pub header: Header,
}

/// What `AckInbox` acknowledges and moves (§7.4). Build with `..Default::default()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxAck {
    /// Wakes, by id. An unknown or acknowledged one is a no-op.
    pub wakes: Vec<String>,
    /// `(channel, cursor or item id)`: move these channels' read cursors forward (never back).
    pub read_cursors: Vec<(String, String)>,
    /// Move every channel's read cursor to this cursor (a digest's) or item id.
    pub read_all_to: Option<String>,
}

/// The answer of `AckInbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Acked {
    /// The wakes this call acknowledged (not those acknowledged before).
    pub acked: Vec<String>,
    /// The read cursors after the call, of the channels that have one.
    pub read_cursors: Vec<ReadCursor>,
}

/// An actor's read cursors: one per channel, and a floor for every channel (`read_all_to`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct InboxRec {
    #[serde(default)]
    pub floor: Option<(u64, u64)>,
    #[serde(default)]
    pub read: BTreeMap<String, (u64, u64)>,
}

impl InboxRec {
    /// The read cursor in `channel` as (revision, seq), the later of the channel's and the floor.
    pub fn at(&self, channel: &str) -> Option<(u64, u64)> {
        match (self.read.get(channel).copied(), self.floor) {
            (Some(a), Some(b)) => Some(if a.1 >= b.1 { a } else { b }),
            (a, b) => a.or(b),
        }
    }

    /// The stream sequence an unread item's event is at or after.
    pub fn unread_from(&self, channel: &str) -> u64 {
        self.at(channel).map(|c| c.1).unwrap_or(0)
    }
}

/// The text of an actor in keys: its principal and profile (no `|`).
pub(crate) fn actor_key(a: &Actor) -> String {
    format!("{}~{}", a.principal, a.profile.as_ref().map(|p| p.as_str()).unwrap_or(""))
}

impl Board {
    /// The inbox's limits (`Open` reports them).
    pub fn inbox_settings(&self) -> &InboxSettings {
        &self.inner.config.inbox
    }

    pub(crate) fn inbox_rec(&self, rd: &mut dyn Rd, a: &Actor) -> Result<InboxRec> {
        Ok(get_json(rd, INBOX, &self.key(&[&actor_key(a)]))?.unwrap_or_default())
    }

    /// The caller's unread items and mentions in a channel (for `Channels`, §8.6).
    pub(crate) fn unread_counts(&self, rd: &mut dyn Rd, rec: &InboxRec, me: &Actor, channel: &str, last_seq: u64) -> Result<(u64, u64)> {
        let from = rec.unread_from(channel);
        let first = if last_seq == 0 { 1 } else { self.first_cseq_at_or_after(rd, channel, last_seq, from)? };
        let unread = (last_seq + 1).saturating_sub(first);
        let mentions = scan_json::<String>(rd, MENTION, &self.prefix(&[&actor_key(me), channel]))?
            .into_iter()
            .filter(|(k, _)| k.rsplit('|').next().and_then(|s| s.parse::<u64>().ok()).is_some_and(|s| s >= from))
            .count() as u64;
        Ok((unread, mentions))
    }

    /// The caller's inbox (§7.4, `Inbox`): its pending wakes, a digest within the budget (§7.6), its read cursors and
    /// its mention count, as one snapshot. Changes nothing: the same wakes are given again until acknowledged.
    pub fn inbox(&self, caller: &Caller, req: &InboxRequest) -> Result<Inbox> {
        let budget = req.budget_bytes.unwrap_or(self.inbox_settings().digest_budget_bytes);
        let now = self.inner.store.now_ms();
        let me = caller.actor();
        let ((wakes, built, read_cursors, mentions, following), snap) = self
            .snapshot(|rd| {
                let grants = self.grants(rd)?;
                let can_read = |c: &str| self.check_with(&grants, caller, Some(c), Verb::Read).is_ok();
                let rec = self.inbox_rec(rd, &me)?;
                let ak = actor_key(&me);
                let mut wakes = vec![];
                for (_, id) in scan_json::<String>(rd, WAKEOPEN, &self.prefix(&[&ak]))? {
                    if let Some(w) = get_json::<Wake>(rd, WAKE, &self.key(&[&ak, &id]))? {
                        if (!req.due_only || w.is_due(now)) && can_read(&w.channel) {
                            wakes.push(w);
                        }
                    }
                }
                wakes.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.created_at.cmp(&b.created_at)).then(a.id.cmp(&b.id)));
                let mut mentions = 0;
                for (k, _) in scan_json::<String>(rd, MENTION, &self.prefix(&[&ak]))? {
                    let mut parts = k.rsplit('|');
                    let seq = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                    let channel = parts.next().unwrap_or("");
                    if seq >= rec.unread_from(channel) && can_read(channel) {
                        mentions += 1;
                    }
                }
                let built = self.build_digest(rd, &grants, caller, &rec, budget)?;
                let read_cursors = self.read_cursors_of(&rec);
                let following = self.following_unread(rd, &can_read, &rec, &me)?;
                Ok((wakes, built, read_cursors, mentions, following))
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        let cursor = self.cursor_of(&snap);
        let digest = built.finish(cursor);
        self.inner.add_pending(crate::meter::ITEMS_DELIVERED, digest.items().count() as u64);
        Ok(Inbox { wakes, digest, read_cursors, mentions, following, now_ms: now, header: Header { revision: snap.head, cursor, replayed: false } })
    }

    fn read_cursors_of(&self, rec: &InboxRec) -> Vec<ReadCursor> {
        rec.read.keys().filter_map(|c| rec.at(c).map(|(r, s)| ReadCursor { channel: c.clone(), cursor: Cursor::new(self.inner.tag, r, s) })).collect()
    }

    /// Acknowledge wakes and move read cursors forward (§7.4, `AckInbox`). Acknowledging twice, or moving a cursor
    /// back, is a no-op; a call that changes nothing takes no revision. Each acknowledgement appends `wake.acked`.
    pub fn ack_inbox(&self, caller: &Caller, ack: &InboxAck) -> Result<(Acked, Header)> {
        for (c, _) in &ack.read_cursors {
            crate::channel::parse(c)?;
        }
        let me = caller.actor();
        let ak = actor_key(&me);
        self.write(caller, None, |ctx| {
            let now = ctx.now_ms();
            let mut acked = vec![];
            for id in &ack.wakes {
                if id.is_empty() || id.contains('|') {
                    continue;
                }
                let wk = self.key(&[&ak, id]);
                let Some(mut w) = get_json::<Wake>(ctx, WAKE, &wk)? else { continue };
                if w.acked_at.is_some() {
                    continue;
                }
                w.acked_at = Some(now);
                ctx.put(WAKE, &wk, &w)?;
                let open = self.key(&[&ak, &w.thread]);
                if get_json::<String>(ctx, WAKEOPEN, &open)?.as_deref() == Some(w.id.as_str()) {
                    ctx.delete(WAKEOPEN, &open)?;
                }
                ctx.emit(types::WAKE_ACKED, Some(&w.id), Some(&w.channel), Some(&w.thread), Some(&me), serde_json::to_value(&w).expect("wakes serialise"))?;
                acked.push(w.id.clone());
            }
            let mut rec = self.inbox_rec(ctx, &me)?;
            let mut moved = false;
            for (c, s) in &ack.read_cursors {
                let cur = self.resolve_cursor(ctx, s)?;
                if rec.at(c).is_none_or(|(_, seq)| cur.seq > seq) {
                    rec.read.insert(c.clone(), (cur.revision, cur.seq));
                    moved = true;
                }
            }
            if let Some(s) = &ack.read_all_to {
                let cur = self.resolve_cursor(ctx, s)?;
                if rec.floor.is_none_or(|(_, seq)| cur.seq > seq) {
                    rec.floor = Some((cur.revision, cur.seq));
                    // Channel cursors behind the floor are the floor now.
                    rec.read.retain(|_, c| c.1 > cur.seq);
                    moved = true;
                }
            }
            if moved {
                ctx.put(INBOX, &self.key(&[&ak]), &rec)?;
                for (k, _) in scan_json::<String>(ctx, MENTION, &self.prefix(&[&ak]))? {
                    let mut parts = k.rsplit('|');
                    let seq = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                    let channel = parts.next().unwrap_or("");
                    if seq < rec.unread_from(channel) {
                        ctx.delete(MENTION, &k)?;
                    }
                }
            }
            let mut cursors = self.read_cursors_of(&rec);
            if let Some((r, s)) = rec.floor {
                // With a floor, every channel is read to it at least; list the floor under "*".
                cursors.push(ReadCursor { channel: "*".to_string(), cursor: Cursor::new(self.inner.tag, r, s) });
            }
            let answer = Acked { acked: acked.clone(), read_cursors: cursors };
            Ok(if acked.is_empty() && !moved { Outcome::Unchanged(answer) } else { Outcome::Changed(answer) })
        })
    }

    /// Record the caller's presence (§7.9, `SetPresence`), appending `presence.changed` with the actor and its
    /// presence. The same presence and session again changes nothing. Presence decides nothing on its own.
    pub fn set_presence(&self, caller: &Caller, presence: Presence, session: Option<&str>) -> Result<(PresenceInfo, Header)> {
        let me = caller.actor();
        let key = self.key(&[&actor_key(&me)]);
        self.write(caller, None, |ctx| {
            let before = get_json::<PresenceInfo>(ctx, PRESENCE, &key)?;
            if let Some(b) = &before {
                if b.presence == presence && b.session.as_deref() == session {
                    return Ok(Outcome::Unchanged(b.clone()));
                }
            }
            let info = PresenceInfo { actor: me.clone(), presence, session: session.map(str::to_string), at: ctx.now_ms(), previous: before.map(|b| b.presence) };
            ctx.put(PRESENCE, &key, &info)?;
            ctx.emit(types::PRESENCE_CHANGED, Some(&format!("actor/{me}")), None, None, Some(&me), serde_json::to_value(&info).expect("presence serialises"))?;
            Ok(Outcome::Changed(info))
        })
    }

    /// Every actor's recorded presence (needs `read` on the board), so that a lead or a host can see who is idle.
    pub fn presence(&self, caller: &Caller) -> Result<(Vec<PresenceInfo>, Header)> {
        let (out, snap) = self
            .snapshot(|rd| {
                self.check(rd, caller, None, Verb::Read)?;
                Ok(scan_json::<PresenceInfo>(rd, PRESENCE, &self.prefix(&[]))?.into_iter().map(|(_, p)| p).collect())
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok((out, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }
}

/// A part's inbox request: record the item an actor works on (None: none), so that a chain's originating item can
/// fall back to it (§7.7).
pub(crate) fn set_origin(ctx: &mut Ctx, actor: &Actor, item: Option<&str>) -> Result<()> {
    let k = ctx.board.key(&[&actor_key(actor)]);
    match item {
        Some(t) => ctx.put(HELD, &k, &t.to_string()),
        None => ctx.delete(HELD, &k).map(|_| ()),
    }
}

pub use deliver::board_actor;
pub(crate) use deliver::{board_item, wake_for};
