//! The repository's event stream (spec/grpc.md "Events", spec/sdk.md `events`): [`crate::Mascc::events`] gives an
//! [`EventStream`], an iterator of events in their JSON form (the one `mascc events --json` prints), in revision
//! order, from a revision (replayed from the store, then live) or from now.
//!
//! - In process ([`crate::open`]): a thread reads the store with mascc-stig-live's `events::Reader`, as `mascc serve` does.
//! - Over a server ([`crate::client`]): the `Events` call, on the client's runtime. A gap (the server could not hold
//!   more for this reader) is given as `{"kind": "gap", "resumeFrom": …}` and, unless `resume` is false, the stream
//!   subscribes again from there; a dropped connection is resumed the same way, from the last event received.
//!
//! The stream holds at most [`HIGH`] unread events: past that it stops reading (the store, or the connection, so that
//! the server sees a slow reader).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// The kinds of event.
pub const EVENT_KINDS: &[&str] = mascc_stig_live::events::KINDS;

/// Unread events past which the stream stops reading.
pub const HIGH: usize = 256;

/// Options of [`crate::Mascc::events`]. `resume` defaults to true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsOptions {
    /// Every event after this revision. None: from now.
    pub since: Option<i64>,
    /// Only these kinds (empty: the default ones).
    pub kinds: Vec<String>,
    /// These kinds too: with `kinds` empty, the default ones and these (an opt-in kind such as `peeked`).
    #[serde(default)]
    pub also: Vec<String>,
    /// Only the events of this work (transaction), task, owner, or workspace (id or name).
    pub txn: Option<i64>,
    pub task: Option<String>,
    pub owner: Option<String>,
    pub workspace: Option<String>,
    /// `off`, `files` (default), `symbols`.
    pub attention: Option<String>,
    /// How long a burst of one work's reads (or writes) may last and still be one event (default 250; 0: per call).
    pub coalesce_ms: Option<i64>,
    /// How many events the server holds for this subscriber.
    pub buffer: Option<i64>,
    /// The user to subscribe for (`signals.events`): a local harness may name one; over TCP it is the token's user.
    pub as_user: Option<String>,
    /// After a gap or a dropped connection, subscribe again from where it was.
    pub resume: bool,
}

impl Default for EventsOptions {
    fn default() -> Self {
        EventsOptions { since: None, kinds: vec![], also: vec![], txn: None, task: None, owner: None, workspace: None, attention: None, coalesce_ms: None, buffer: None, as_user: None, resume: true }
    }
}

impl EventsOptions {
    pub fn since(mut self, r: i64) -> Self {
        self.since = Some(r);
        self
    }
    pub fn kinds<S: Into<String>>(mut self, k: impl IntoIterator<Item = S>) -> Self {
        self.kinds = k.into_iter().map(Into::into).collect();
        self
    }
    pub fn also<S: Into<String>>(mut self, k: impl IntoIterator<Item = S>) -> Self {
        self.also = k.into_iter().map(Into::into).collect();
        self
    }

    /// Unknown kinds and attentions are `invalid`.
    pub(crate) fn check(&self) -> Result<()> {
        if let Some(k) = self.kinds.iter().chain(&self.also).find(|k| !EVENT_KINDS.contains(&k.as_str())) {
            return Err(invalid(format!("no event kind {k:?}: the kinds are {}", EVENT_KINDS.join(", "))));
        }
        if let Some(a) = self.attention.as_deref().filter(|a| mascc_stig_live::events::Attention::parse(a).is_none()) {
            return Err(invalid(format!("`attention` is one of off, files, symbols, not {a:?}")));
        }
        Ok(())
    }
}

/// The SDK has no `invalid` code (it is a protocol code, spec/grpc.md): as a server's `invalid` arrives.
fn invalid(m: String) -> Error {
    Error::Internal(format!("invalid: {m}"))
}

/// What feeds a stream: events, or the error that ended it.
pub(crate) type Item = Result<Value>;

/// The sending side, for the thread or task that reads.
pub(crate) struct Feed {
    tx: SyncSender<Item>,
    pub stop: Arc<AtomicBool>,
}

impl Feed {
    /// Queue an item without blocking: false when the stream is closed, `Err(item)` when it is full.
    pub fn try_put(&self, item: Item) -> std::result::Result<bool, Item> {
        if self.stop.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match self.tx.try_send(item) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(i)) => Err(i),
            Err(TrySendError::Disconnected(_)) => Ok(false),
        }
    }

    /// Queue an item, waiting for room (in a thread of its own): false when the stream is closed.
    pub fn put(&self, mut item: Item) -> bool {
        loop {
            match self.try_put(item) {
                Ok(open) => return open,
                Err(back) => {
                    item = back;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// An event subscription. `for e in stream` blocks for each next event (and ends with the stream, or yields its
/// error); [`EventStream::next_timeout`] waits at most a while; [`EventStream::revision`] is where to resume.
/// Dropping it ends the subscription.
pub struct EventStream {
    rx: Receiver<Item>,
    stop: Arc<AtomicBool>,
    revision: i64,
    done: bool,
}

impl EventStream {
    pub(crate) fn new(since: Option<i64>) -> (EventStream, Feed) {
        let (tx, rx) = std::sync::mpsc::sync_channel(HIGH);
        let stop = Arc::new(AtomicBool::new(false));
        (EventStream { rx, stop: stop.clone(), revision: since.unwrap_or(-1), done: false }, Feed { tx, stop })
    }

    /// The revision of the last event this stream gave; before any, the one it started from (`since`, or the store's
    /// revision when it was opened without one).
    pub fn revision(&self) -> i64 {
        self.revision
    }

    /// The next event, waiting at most `d`: None when `d` passed or the stream ended.
    pub fn next_timeout(&mut self, d: Duration) -> Option<Result<Value>> {
        if self.done {
            return None;
        }
        match self.rx.recv_timeout(d) {
            Ok(item) => Some(self.took(item)),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                self.done = true;
                None
            }
        }
    }

    fn took(&mut self, item: Item) -> Item {
        match &item {
            Ok(e) if e.get("kind").and_then(Value::as_str) != Some("gap") => {
                if let Some(r) = e.get("revision").and_then(Value::as_i64) {
                    self.revision = self.revision.max(r);
                }
            }
            Err(_) => self.done = true,
            _ => {}
        }
        item
    }

    /// End the subscription.
    pub fn close(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.done = true;
    }
}

impl Iterator for EventStream {
    type Item = Result<Value>;

    fn next(&mut self) -> Option<Result<Value>> {
        if self.done {
            return None;
        }
        match self.rx.recv() {
            Ok(item) => Some(self.took(item)),
            Err(_) => {
                self.done = true;
                None
            }
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The in-process stream: a thread that reads the store of `ctx` every `coalesce_ms` (at least 20 ms).
pub(crate) fn local(ctx: &mascc_stig_git::context::RepoContext, o: &EventsOptions) -> Result<EventStream> {
    o.check()?;
    let lo = mascc_stig_live::events::Options {
        kinds: (!o.kinds.is_empty()).then(|| o.kinds.clone()),
        also: o.also.clone(),
        txn: o.txn,
        task: o.task.clone(),
        owner: o.owner.clone(),
        workspace: o.workspace.clone(),
        attention: o.attention.as_deref().and_then(mascc_stig_live::events::Attention::parse).unwrap_or_default(),
        coalesce_ms: o.coalesce_ms.unwrap_or(mascc_stig_live::events::DEFAULT_COALESCE_MS),
        reader: o.as_user.clone().filter(|u| !u.trim().is_empty()).unwrap_or_else(mascc_stig_core::workspace::this_user),
    };
    let every = Duration::from_millis(lo.coalesce_ms.max(20) as u64);
    let mut reader = mascc_stig_live::events::Reader::open(ctx, lo, o.since)?;
    let (stream, feed) = EventStream::new(Some(reader.cursor()));
    std::thread::Builder::new()
        .name("mascc-events".into())
        .spawn(move || {
            while !feed.stopped() {
                match reader.poll() {
                    Ok(events) => {
                        for e in events {
                            if !feed.put(Ok(e)) {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        feed.put(Err(e.into()));
                        return;
                    }
                }
                std::thread::sleep(every);
            }
        })
        .map_err(|e| Error::Internal(e.to_string()))?;
    Ok(stream)
}
