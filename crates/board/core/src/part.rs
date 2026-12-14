//! The part API (spec/board.md §1.5): how a layer beside the messaging core plugs into it in process.
//!
//! The core never names a part's concepts; a part (today one, the work layer in `src/work/`: tasks, readiness,
//! claims) uses only the crate's public API and what this module exports. What a part gets:
//!
//! - **Its own record namespace.** [`Part::tables`] names its tables (kernel records, keys under the board's scope from
//!   [`Board::key`]); it reads and writes them through [`Ctx`] and [`Rd`] with [`get_json`] and [`scan_json`], and
//!   never names the core's tables (the check in `layers.rs` keeps it so). A board's delete removes them (§2.12).
//!   Its reserved label prefix is `mascc.task` (§3.5): it sets those labels on its items, clients cannot.
//! - **The core's transaction.** Every hook runs inside the write that caused it, after the core's own checks:
//!   a veto (`before_*`, `check_*`) fails the write with the error it returns, nothing written; what an after hook
//!   writes (records, events, counters, other items) commits with the change or not at all. A part's own calls write
//!   with [`Board::write`] and read with [`Board::snapshot`], as the core's do.
//! - **Items.** [`Board::load`], [`Board::insert`] (a post: indexes, `item.posted`, every part's and the inbox's
//!   hooks), [`Board::save`] and [`Board::save_and_emit`]; edges with
//!   [`Board::add_edge`], [`Board::edges_into`], [`Board::edges_out_of`].
//! - **Events.** [`Ctx::emit`] appends its own event types (`mascc.board.task.*`, `mascc.board.claim.*`) to the
//!   board's log; [`Part::event_item_key`] tells the core which body key holds the item an event is about.
//! - **Inbox requests** ([`crate::inbox`]): `wake_for` wakes an actor about an item with a reason of the part's
//!   (`brief`, `task`), `answers` and `request_of` read the registered requests (§7.1), `set_origin` records the item an actor works on (the originating item of its chains, §7.7),
//!   `board_item` makes a notice from the board itself; [`Part::digest_sections`] adds digest sections.
//! - **Kernel leases** with fencing tokens: [`Ctx::lease`], [`Ctx::acquire_lease`] and the others in a write;
//!   [`Board::touch_lease`] outside one (a heartbeat takes no revision).
//! - **Short keys** (§15.1): [`Board::resolve_id`] (in a transaction), [`Board::resolve_now`] (before one) and
//!   [`Board::resolve_refs`] turn a `<channel>-<seq>` a request gives for an item into the item's id.
//! - **The board**: permissions ([`Board::check`], [`Board::check_with`], [`Board::grants`], [`Board::tier_of`]),
//!   its configuration ([`Board::config`], where the part's settings ride), the store's clock ([`Board::now_ms`]),
//!   its head ([`Board::head`]), a read counted for metering ([`Board::count_read`]), errors filled in
//!   ([`Board::fail`], [`Board::kernel_err`]).
//!
//! **Wire slots.** The wire (mascc.board.v1) carries a few of the work layer's fields on core messages: `Item.task`,
//! `ThreadInfo.task_state`, `Filter.task_states`, `ThreadsRequest.task_states`, `Reply.claim_token`, `BoardConfig.tasks`. The core stores and passes
//! them and never reads them: the part fills and checks them through its hooks ([`Part::before_reply`] gets the
//! token, [`Part::thread_info`] fills the state, [`Part::filter_admits`] reads the filter, [`Part::thread_admits`] the `Threads` request's states). Each is marked
//! `part-slot` in the core's source and counted by `layers.rs`.
//!
//! The parts of a build are listed in `lib.rs` ([`crate::parts`]), the one place that names both layers.

pub(crate) use crate::edges::{check_edge_type, check_end, is_external, Edge};
pub(crate) use crate::error::{BoardError, Code, Result};
pub(crate) use crate::events::{Event, Filter};
pub(crate) use crate::ids::new_id;
pub(crate) use crate::inbox::{answers, board_item, request_of, set_origin, wake_for};
pub(crate) use crate::items::{check_client_labels, check_refs, check_text, check_to, WriteOptions, DEFAULT_READ_LIMIT, MAX_LABELS, MAX_READ_LIMIT, MAX_TEXT};
pub(crate) use crate::store::{digest, get_json, num, scan_json, Ctx, Header, Idem, Outcome, Rd, Snap, StoredItem};
pub(crate) use crate::access::Caller;
pub(crate) use crate::Board;

use crate::items::ThreadsRequest;
use crate::model::{Actor, Item, ThreadInfo};

/// What a part tells the inbox about a thread's root that originates chains (§7.7): the pair brake counts wakes per
/// originating item, and a brake's notice goes to its owner, in its thread.
pub(crate) struct Origin {
    pub owner: Option<Actor>,
}

/// A part beside the core. Every method has a default that does nothing, so a part implements what it needs.
pub(crate) trait Part: Sync {
    /// Its name, as `Open` lists it (§1.3).
    #[allow(dead_code)]
    fn name(&self) -> &'static str;

    /// Its tables (record namespace): a board's delete removes them.
    fn tables(&self) -> &'static [&'static str] {
        &[]
    }

    // ---- vetoes: an error fails the write ----

    /// A reply into the thread of `root`, with the token the request carries (`Reply.claim_token`), before anything
    /// else of the reply is checked but its kind and data.
    fn before_reply(&self, _ctx: &mut Ctx, _root: &str, _token: Option<u64>) -> Result<()> {
        Ok(())
    }

    /// An edit or a label change of `item`, after the author's permission and the revision condition.
    fn before_change(&self, _item: &Item) -> Result<()> {
        Ok(())
    }

    /// A delete of `item`, after the author's permission and the revision condition.
    fn before_delete(&self, _item: &Item) -> Result<()> {
        Ok(())
    }

    /// A new edge into `target`, before the core looks for an existing one.
    fn before_link(&self, _target: &Item, _edge_type: &str, _blocking: bool) -> Result<()> {
        Ok(())
    }

    /// A new edge that does not exist yet, before it is stored (cycles).
    fn check_new_edge(&self, _ctx: &mut Ctx, _from: &str, _to: &str, _edge_type: &str, _blocking: bool) -> Result<()> {
        Ok(())
    }

    /// The removal of edge `e` into `target`.
    fn before_unlink(&self, _target: &Item, _e: &Edge) -> Result<()> {
        Ok(())
    }

    // ---- after hooks, in the same transaction ----

    /// An item was posted (a root, or a reply to `parent`), before the inbox addresses and wakes.
    fn after_post(&self, _ctx: &mut Ctx, _item: &Item, _parent: Option<&Item>) -> Result<()> {
        Ok(())
    }

    /// `Link` added `e`, or `Unlink` removed it: the items the change made ready (`Unlinked.readied`).
    fn edge_changed(&self, _ctx: &mut Ctx, _e: &Edge) -> Result<Vec<String>> {
        Ok(vec![])
    }

    /// The board is being deleted, before its tables are cleared: remove what is not in them (kernel leases).
    fn board_deleting(&self, _ctx: &mut Ctx) -> Result<()> {
        Ok(())
    }

    // ---- what the core asks ----

    /// Whether edges of this type are the part's blocking edges (`Edge.blocking`).
    fn edge_blocking(&self, _edge_type: &str) -> bool {
        false
    }

    /// Fill the part's fields of a thread in a listing.
    fn thread_info(&self, _info: &mut ThreadInfo) {}

    /// The key of an event's body that holds the item it is about, for the part's event types.
    fn event_item_key(&self, _event_type: &str) -> Option<&'static str> {
        None
    }

    /// Whether the part's filters of `f` admit `e` (true when `f` sets none of them).
    fn filter_admits(&self, _f: &Filter, _e: &Event) -> bool {
        true
    }

    /// Whether `Threads` asks the part to filter (it sets one of the part's fields of the request).
    fn threads_filter(&self, _req: &ThreadsRequest) -> bool {
        false
    }

    /// Whether the part's filters of a `Threads` request admit the thread of `root` (true when it sets none).
    fn thread_admits(&self, _req: &ThreadsRequest, _root: &Item) -> bool {
        true
    }

    /// Whether a thread's root originates chains (§7.7).
    fn origin(&self, _root: &Item) -> Option<Origin> {
        None
    }

    /// The digest sections the part adds (between the addressed items and the followed threads, §7.6).
    fn digest_sections(&self) -> &'static [&'static str] {
        &[]
    }

    /// The part's section for an unread item of `me` (one of [`Part::digest_sections`]), if it takes it.
    fn digest_section(&self, _me: &Actor, _item: &Item) -> Option<&'static str> {
        None
    }
}

/// Every part of this build.
pub(crate) fn all() -> &'static [&'static dyn Part] {
    crate::parts()
}

/// Run a veto or a hook of every part, in order; the first error wins.
pub(crate) fn each(mut f: impl FnMut(&dyn Part) -> Result<()>) -> Result<()> {
    for p in all() {
        f(*p)?;
    }
    Ok(())
}

/// The tables of every part.
pub(crate) fn tables() -> impl Iterator<Item = &'static str> {
    all().iter().flat_map(|p| p.tables().iter().copied())
}

impl Board {
    /// The board's configuration (a part's settings ride in it).
    pub(crate) fn config(&self) -> &crate::BoardConfig {
        &self.inner.config
    }

    /// The store's clock, in ms.
    pub(crate) fn now_ms(&self) -> i64 {
        self.inner.store.now_ms()
    }

    /// The tenant's head revision, as the store has it now.
    pub(crate) fn head(&self) -> Result<u64> {
        self.inner.store.head(&self.inner.tenant).map_err(BoardError::from)
    }

    /// Count a read call (§9.5).
    pub(crate) fn count_read(&self) {
        self.inner.count_read();
    }

    /// Extend a kernel lease outside a write: no revision, no event (§6.3).
    pub(crate) fn touch_lease(&self, name: &str, token: u64, ttl: Option<std::time::Duration>) -> std::result::Result<mascc_kernel::Lease, mascc_kernel::Error> {
        self.inner.store.touch_lease(&self.inner.tenant, name, token, ttl)
    }
}
