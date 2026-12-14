//! The event log (spec/board.md §8): every change is an event in the board's kernel stream, in the CloudEvents
//! envelope of mascc-kernel; `Wait` is selective receive from a cursor, and [`Events`] streams from one.
//!
//! An event is visible to a caller who may `read` its channel; an event with no channel (presence, a schema
//! registered, a grant changed) to anyone who may `read` the board as a whole, that is on `*` (§8.5).

use crate::access::Caller;
use crate::channel;
use crate::cursor::{Cursor, START};
use crate::error::{BoardError, Result};
use crate::model::{Actor, Item};
use crate::store::Header;
use crate::Board;
use crate::access::BoardGrants;
use mascc_identity::Verb;
use mascc_kernel::envelope::Envelope;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// The core's event types (§8.2); a part appends its own (the work layer's `mascc.board.task.*` and
/// `mascc.board.claim.*`, beside these in the public `events::types`). Changes within a major version are additive; a
/// client ignores types it does not know.
pub mod types {
    pub const CHANNEL_CREATED: &str = "mascc.board.channel.created.v1";
    pub const ITEM_POSTED: &str = "mascc.board.item.posted.v1";
    pub const ITEM_EDITED: &str = "mascc.board.item.edited.v1";
    pub const ITEM_DELETED: &str = "mascc.board.item.deleted.v1";
    pub const ITEM_REACTED: &str = "mascc.board.item.reacted.v1";
    pub const ITEM_LABELED: &str = "mascc.board.item.labeled.v1";
    pub const EDGE_ADDED: &str = "mascc.board.edge.added.v1";
    pub const EDGE_REMOVED: &str = "mascc.board.edge.removed.v1";
    pub const WAKE_CREATED: &str = "mascc.board.wake.created.v1";
    pub const WAKE_ACKED: &str = "mascc.board.wake.acked.v1";
    pub const PRESENCE_CHANGED: &str = "mascc.board.presence.changed.v1";
    pub const SCHEMA_REGISTERED: &str = "mascc.board.schema.registered.v1";
    pub const GRANT_CHANGED: &str = "mascc.board.grant.changed.v1";
    /// The board was deleted (§2.12): the only event left of it, and the last a stream on it gives.
    pub const BOARD_DELETED: &str = "mascc.board.board.deleted.v1";

    /// The types whose body is an item.
    pub fn is_item(t: &str) -> bool {
        matches!(t, ITEM_POSTED | ITEM_EDITED | ITEM_DELETED | ITEM_REACTED | ITEM_LABELED)
    }
}

/// One event of the board's log (§8.2).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Event {
    pub id: String,
    pub source: String,
    /// `mascc.board.item.posted.v1`, ...
    pub event_type: String,
    /// The item, task, channel or actor it is about.
    pub subject: Option<String>,
    pub time_ms: i64,
    pub dataschema: Option<String>,
    pub revision: u64,
    /// The position just after this event.
    pub cursor: Cursor,
    pub channel: Option<String>,
    pub thread: Option<String>,
    /// The actor it is about (wakes, presence, claims), if any.
    pub actor: Option<Actor>,
    /// The body.
    pub data: serde_json::Value,
}

impl Event {
    /// The item of an `item.*` event (the item after the change), or of a part's event about an item (the work
    /// layer's `task.*` events: the task).
    pub fn item(&self) -> Option<Item> {
        if types::is_item(&self.event_type) {
            return serde_json::from_value(self.data.clone()).ok();
        }
        let key = crate::part::all().iter().find_map(|p| p.event_item_key(&self.event_type))?;
        serde_json::from_value(self.data.get(key)?.clone()).ok()
    }

    /// The event as a CloudEvents envelope, with `revision`, `cursor`, `channel` and `thread` as extensions.
    pub fn envelope(&self) -> Envelope {
        let mut e = Envelope {
            specversion: mascc_kernel::envelope::SPEC_VERSION.to_string(),
            id: self.id.clone(),
            source: self.source.clone(),
            event_type: self.event_type.clone(),
            subject: self.subject.clone(),
            time: None,
            dataschema: self.dataschema.clone(),
            datacontenttype: Some(mascc_kernel::envelope::JSON.to_string()),
            data: Some(self.data.clone()),
            extensions: Default::default(),
        }
        .time_ms(self.time_ms)
        .extension("revision", self.revision)
        .extension("cursor", self.cursor.to_string());
        if let Some(c) = &self.channel {
            e = e.extension("channel", c.clone());
        }
        if let Some(t) = &self.thread {
            e = e.extension("thread", t.clone());
        }
        e
    }
}

/// A server-side filter over the log (§8.5): an event matches when every list that is not empty matches (a list
/// matches when one of its entries does). Build with `..Default::default()`: fields may be added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Exact channels, or prefixes ending in `/`.
    pub channels: Vec<String>,
    pub threads: Vec<String>,
    pub types: Vec<String>,
    /// Item events whose item is addressed to the caller (named in `to`, or a direct channel it is a member of).
    pub to_me: bool,
    /// Item events whose item has `key=value`, or `key` with any value.
    pub labels: Vec<String>,
    /// The work layer's: `task.state` events of tasks entering one of these states.
    pub task_states: Vec<crate::TaskState>, // part-slot
    /// Events about these actors (wakes, presence, claims).
    pub actors: Vec<Actor>,
    /// Item events whose item one of these actors wrote.
    pub authors: Vec<Actor>,
    /// Item events whose item has one of these kinds: an item kind (`message`, `task`) or a message kind (`ask`).
    pub kinds: Vec<String>,
}

impl Filter {
    pub fn thread(id: impl Into<String>) -> Filter {
        Filter { threads: vec![id.into()], ..Default::default() }
    }

    pub fn matches(&self, e: &Event, me: &Actor) -> bool {
        if !self.channels.is_empty() && !e.channel.as_deref().is_some_and(|c| self.channels.iter().any(|f| channel::matches_filter(f, c))) {
            return false;
        }
        if !self.threads.is_empty() && !e.thread.as_ref().is_some_and(|t| self.threads.contains(t)) {
            return false;
        }
        if !self.types.is_empty() && !self.types.contains(&e.event_type) {
            return false;
        }
        if !crate::part::all().iter().all(|p| p.filter_admits(self, e)) {
            return false;
        }
        if !self.actors.is_empty() && !e.actor.as_ref().is_some_and(|a| self.actors.contains(a)) {
            return false;
        }
        let item_filters = self.to_me || !self.labels.is_empty() || !self.authors.is_empty() || !self.kinds.is_empty();
        if !item_filters {
            return true;
        }
        let item = match types::is_item(&e.event_type).then(|| e.item()).flatten() {
            Some(i) => i,
            None => return false,
        };
        if self.to_me && !item.addresses(me) {
            return false;
        }
        if !self.labels.is_empty()
            && !self.labels.iter().any(|l| match l.split_once('=') {
                Some((k, v)) => item.labels.get(k).is_some_and(|x| x == v),
                None => item.labels.contains_key(l),
            })
        {
            return false;
        }
        if !self.authors.is_empty() && !self.authors.contains(&item.author) {
            return false;
        }
        if !self.kinds.is_empty() && !self.kinds.iter().any(|k| *k == item.kind || item.message_kind.as_deref() == Some(k.as_str())) {
            return false;
        }
        true
    }
}

/// How `Wait` waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitOptions {
    /// At most this many matching events (default 100; clamped to at most 1,000, §4.3; zero means the default).
    pub limit: usize,
    /// Return with none after this long (default 30 s; clamped to at most 5 min, §4.3). Zero returns at once: the
    /// wire's "absent or 0 means the default" is the server's to map, to [`DEFAULT_WAIT`].
    pub timeout: Duration,
}

impl Default for WaitOptions {
    fn default() -> WaitOptions {
        WaitOptions { limit: 100, timeout: Duration::from_secs(30) }
    }
}

pub const MAX_WAIT: Duration = Duration::from_secs(300);
pub const DEFAULT_WAIT: Duration = Duration::from_secs(30);
pub const DEFAULT_WAIT_LIMIT: usize = 100;
pub const MAX_WAIT_LIMIT: usize = 1000;

/// The answer of `Wait`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Waited {
    /// The matching events, in order (empty: the timeout passed).
    pub events: Vec<Event>,
    /// The cursor after the last event examined: wait from here next.
    pub cursor: Cursor,
    pub header: Header,
}

/// One answer of [`Events`] (§8.4).
#[derive(Debug, Clone, PartialEq)]
pub enum Streamed {
    /// The first: the cursor the stream starts at.
    Started(Cursor),
    Event(Box<Event>),
    /// Nothing matched for the progress interval: the current cursor, to save one's place.
    Progress(Cursor),
}

/// How [`Board::events`] streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventsOptions {
    /// A progress mark after this long without a match (default 10 s).
    pub progress: Duration,
}

impl Default for EventsOptions {
    fn default() -> EventsOptions {
        EventsOptions { progress: Duration::from_secs(10) }
    }
}

/// The events after a cursor, then new ones as they are written, in order (§8.4): a blocking iterator. It ends only
/// with an error: `compacted`, or `not-found` reason `board` after the board's `board.deleted` event (§2.12); drop it
/// to stop.
pub struct Events {
    board: Board,
    caller: Caller,
    filter: Filter,
    cursor: Cursor,
    progress: Duration,
    started: bool,
    buffered: VecDeque<Event>,
    batch_end: Cursor,
    failed: bool,
    /// The board's `board.deleted` event was given: the next is the end (§2.12).
    deleted: bool,
}

impl Events {
    /// Where the stream is: after the last event it returned or examined.
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }
}

impl Iterator for Events {
    type Item = Result<Streamed>;

    fn next(&mut self) -> Option<Result<Streamed>> {
        if self.failed {
            return None;
        }
        if !self.started {
            self.started = true;
            return Some(Ok(Streamed::Started(self.cursor)));
        }
        if self.deleted {
            self.failed = true;
            let a = self.board.address();
            let m = format!("the board {:?} of project {} was deleted (spec/board.md §2.12): open it again to see whether it was made again", a.board, a.project);
            return Some(Err(self.board.fail(BoardError::not_found("board", m))));
        }
        loop {
            if let Some(e) = self.buffered.pop_front() {
                // After the batch's last event, continue where the wait stopped examining.
                self.cursor = if self.buffered.is_empty() { self.batch_end } else { e.cursor };
                if e.event_type == types::BOARD_DELETED {
                    self.cursor = e.cursor;
                    self.buffered.clear();
                    self.deleted = true;
                }
                return Some(Ok(Streamed::Event(Box::new(e))));
            }
            match self.board.wait_raw(&self.caller, self.cursor, &self.filter, 256, self.progress) {
                Ok((events, cursor)) if events.is_empty() => {
                    self.cursor = cursor;
                    return Some(Ok(Streamed::Progress(cursor)));
                }
                Ok((events, cursor)) => {
                    self.batch_end = cursor;
                    self.buffered.extend(events);
                }
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.board.inner.streams_open.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Board {
    fn decode_event(&self, k: &mascc_kernel::Event) -> Option<Event> {
        let env: Envelope = serde_json::from_slice(&k.data).ok()?;
        let ext = |n: &str| env.extensions.get(n).and_then(|v| v.as_str()).map(str::to_string);
        Some(Event {
            id: env.id.clone(),
            source: env.source.clone(),
            event_type: env.event_type.clone(),
            subject: env.subject.clone(),
            time_ms: k.time_ms,
            dataschema: env.dataschema.clone(),
            revision: k.revision,
            cursor: Cursor::new(self.inner.tag, k.revision, k.seq + 1),
            channel: ext("channel"),
            thread: ext("thread"),
            actor: env.extensions.get("actor").and_then(|v| serde_json::from_value(v.clone()).ok()),
            data: env.data.unwrap_or(serde_json::Value::Null),
        })
    }

    /// Whether `caller` may see `e`, with a cache of decisions per channel.
    fn visible(&self, grants: &BoardGrants, caller: &Caller, e: &Event, cache: &mut HashMap<Option<String>, bool>) -> bool {
        if let Some(v) = cache.get(&e.channel) {
            return *v;
        }
        let ok = self.check_with(grants, caller, e.channel.as_deref(), Verb::Read).is_ok();
        cache.insert(e.channel.clone(), ok);
        ok
    }

    /// `filter` with its threads given as short keys resolved to their ids (§15.1).
    fn resolve_filter(&self, caller: &Caller, filter: &Filter) -> Result<Filter> {
        let mut f = filter.clone();
        if f.threads.iter().any(|t| crate::keys::parse_key(t).is_some()) {
            f.threads = self.snapshot(|rd| self.resolve_ids(rd, caller, &filter.threads))?.0;
        }
        Ok(f)
    }

    /// Check a filter's channels: each a board path or a prefix of one; an exact channel the caller may not read is
    /// refused (`forbidden`), not a wait that never ends; a prefix only leaves out what the caller may not read (§8.5).
    fn check_filter(&self, caller: &Caller, filter: &Filter) -> Result<()> {
        for c in &filter.channels {
            channel::parse(c.trim_end_matches('/'))?;
        }
        let exact: Vec<&String> = filter.channels.iter().filter(|c| !c.ends_with('/')).collect();
        if exact.is_empty() {
            return Ok(());
        }
        let (grants, _) = self.snapshot(|rd| self.grants(rd))?;
        for c in exact {
            self.check_with(&grants, caller, Some(c), Verb::Read)?;
        }
        Ok(())
    }

    /// Wait from `from` for at most `limit` events `filter` matches and `caller` may see; the events and the cursor
    /// after the last event examined.
    pub(crate) fn wait_raw(&self, caller: &Caller, from: Cursor, filter: &Filter, limit: usize, timeout: Duration) -> Result<(Vec<Event>, Cursor)> {
        let (grants, _) = self.snapshot(|rd| self.grants(rd))?;
        let me = caller.actor();
        let matched: RefCell<Vec<Event>> = RefCell::new(vec![]);
        let last_seq = Cell::new(from.seq.saturating_sub(1));
        let cache = RefCell::new(HashMap::new());
        let stream = self.inner.stream.clone();
        let f = |k: &mascc_kernel::Event| -> bool {
            if k.stream != stream || !from.admits(k.seq) {
                return false;
            }
            last_seq.set(last_seq.get().max(k.seq));
            let e = match self.decode_event(k) {
                Some(e) => e,
                None => return false,
            };
            // The board's end is given whatever the filter and the grants (§2.12).
            if e.event_type == types::BOARD_DELETED {
                matched.borrow_mut().push(e);
                return true;
            }
            if filter.matches(&e, &me) && self.visible(&grants, caller, &e, &mut cache.borrow_mut()) {
                matched.borrow_mut().push(e);
                return true;
            }
            false
        };
        let opts = mascc_kernel::WaitOptions { limit: limit.max(256), timeout, poll: Duration::from_millis(250) };
        let page = mascc_kernel::wait_from(&*self.inner.store, &self.inner.tenant, from.revision, &opts, Some(&f)).map_err(|e| self.fail(self.kernel_err(e)))?;
        let mut events = matched.into_inner();
        // Nothing after the board's end: the wait stops at it (§2.12).
        if let Some(i) = events.iter().position(|e| e.event_type == types::BOARD_DELETED) {
            events.truncate(i + 1);
            let c = events[i].cursor;
            return Ok((events, c));
        }
        if events.len() > limit {
            events.truncate(limit);
            let c = events.last().expect("limit > 0").cursor;
            return Ok((events, c));
        }
        Ok((events, Cursor::new(self.inner.tag, page.next, last_seq.get() + 1)))
    }

    /// Where a wait or stream starts: the cursor (or item id) given, or the log's end now.
    /// [`START`]: the log's start, its oldest event kept (§8.3).
    fn start(&self, from: Option<&str>) -> Result<Cursor> {
        let from_start = from == Some(START);
        let from = from.filter(|_| !from_start);
        let ((c, exists), snap) = self.snapshot(|rd| Ok((from.map(|s| self.resolve_cursor(rd, s)).transpose()?, self.exists_in(rd)?)))?;
        if !exists {
            return Err(crate::delete::no_board(self));
        }
        if from_start {
            return Ok(match self.inner.store.read(&self.inner.tenant, 1, 1) {
                Err(mascc_kernel::Error::Compacted { oldest, .. }) => Cursor::new(self.inner.tag, oldest, 1),
                _ => Cursor::new(self.inner.tag, 1, 1),
            });
        }
        Ok(c.unwrap_or_else(|| self.cursor_of(&snap)))
    }

    /// Selective receive (§8.5, `Wait`): return as soon as at least one event after `from` (a cursor or an item id;
    /// None: the log's end now) matches `filter`, or after the timeout with none. Either way the answer's cursor is
    /// where to wait from next, so nothing between one wait and the next is lost.
    pub fn wait(&self, caller: &Caller, from: Option<&str>, filter: &Filter, opts: &WaitOptions) -> Result<Waited> {
        // Durations and counts are clamped, never refused (§4.3).
        let timeout = opts.timeout.min(MAX_WAIT);
        let limit = if opts.limit == 0 { DEFAULT_WAIT_LIMIT } else { opts.limit.min(MAX_WAIT_LIMIT) };
        let start = self.start(from).map_err(|e| self.fail(e))?;
        let filter = &self.resolve_filter(caller, filter).map_err(|e| self.fail(e))?;
        self.check_filter(caller, filter).map_err(|e| self.fail(e))?;
        self.inner.add_pending(crate::meter::WAITS, 1);
        self.inner.count_read();
        self.inner.streams_open.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        let out = (|| -> Result<(Vec<Event>, Cursor)> {
            let mut cursor = start;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let (events, next) = self.wait_raw(caller, cursor, filter, limit, left)?;
                cursor = next;
                if !events.is_empty() || Instant::now() >= deadline {
                    return Ok((events, cursor));
                }
            }
        })();
        self.inner.streams_open.fetch_sub(1, Ordering::SeqCst);
        let (events, cursor) = out?;
        let head = self.inner.store.head(&self.inner.tenant).map_err(BoardError::from)?;
        Ok(Waited { events, cursor, header: Header { revision: head, cursor, replayed: false } })
    }

    /// Stream the events after `from` (a cursor or item id; None: the log's end now), then new ones (§8.4, `Events`).
    pub fn events(&self, caller: &Caller, from: Option<&str>, filter: Filter, opts: EventsOptions) -> Result<Events> {
        let cursor = self.start(from).map_err(|e| self.fail(e))?;
        let filter = self.resolve_filter(caller, &filter).map_err(|e| self.fail(e))?;
        self.check_filter(caller, &filter).map_err(|e| self.fail(e))?;
        // A cursor behind the retention fails now, not at the first read.
        if let Err(e) = self.inner.store.read(&self.inner.tenant, cursor.revision, 1) {
            return Err(self.fail(self.kernel_err(e)));
        }
        self.inner.add_pending(crate::meter::STREAMS_OPENED, 1);
        self.inner.count_read();
        self.inner.streams_open.fetch_add(1, Ordering::SeqCst);
        Ok(Events { board: self.clone(), caller: caller.clone(), filter, cursor, progress: opts.progress, started: false, buffered: VecDeque::new(), batch_end: cursor, failed: false, deleted: false })
    }
}
