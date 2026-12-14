//! The core of mascc's board (spec/board.md §2–§4, §8, §9.3–§9.5), as a library on the storage kernel.
//!
//! A [`Board`] is opened on a [`mascc_kernel::Store`] (SQLite for local use, the in-memory backend for tests; any
//! backend that meets the kernel's suite) with a [`BoardConfig`] naming its organisation, project and board. Every
//! operation takes a [`Caller`] (principal, optional profile, optional capabilities) and is checked against the
//! board's grants (§9.3, through mascc-identity) before it reads or writes anything.
//!
//! # What it does
//!
//! - **The model** ([`model`]): channels as paths, created by their first post, with direct channels
//!   `direct/<a>+<b>` ([`channel`]); threads one level deep; items with every field of §3.1; authors and trust tiers
//!   set from the caller, never from the request (§3.2); references; tombstones; reactions.
//! - **Labels** with the reserved `mascc.` prefix and compare-and-set ([`Board::label`], §3.5).
//! - **Typed data**: JSON Schemas registered as immutable `name@version`, limited to the subset of §3.6, checked
//!   on every write in its transaction ([`Board::register_schema`]).
//! - **Writes** (§4): every write is one kernel transaction taking one revision; idempotency keys per principal with
//!   a digest of the request ([`WriteOptions::idempotency_key`]); conditions `after` and `if_revision`.
//! - **The event log** (§8): every change is an event in the board's kernel stream, in the kernel's CloudEvents
//!   envelope; [`Board::read`] and [`Board::threads`] are snapshots that give the [`Cursor`] they reflect;
//!   [`Board::events`] streams from a cursor with progress marks; [`Board::wait`] is selective receive with a
//!   [`Filter`], so nothing between a read and a wait is lost. A cursor behind a compacted log fails with
//!   `compacted` and the oldest cursor.
//! - **Grants and tenancy** (§9.3, §9.4): the most specific grant decides; profiles and capabilities only narrow;
//!   locally an implicit grant of every verb on `*` to everyone, which stays when other grants are set ([`access`]).
//! - **Metering** (§9.5): counters per project, recorded in the write transactions ([`meter`]).
//! - **Edges** (§2.5, `edges.rs`): [`Board::link`], [`Board::unlink`] and [`Board::edges`] link any two items; which
//!   types block is the work layer's.
//! - **The work layer** (§5, §6; `src/work/`): tasks and claims on the part API ([`Board::create_task`],
//!   [`Board::plan_tasks`], readiness computed in the write that changes it ([`Board::ready_tasks`]), cycles refused
//!   and unresolvable ends failing closed, [`Board::claim_task`] on the kernel's leases (the fencing token is the
//!   revision at acquisition), [`Board::renew_claim`] (a bare heartbeat takes no revision), release, block, settle,
//!   cancel, assign, the reaper ([`Board::reap_expired_claims`], [`Board::spawn_reaper`]) and [`run`], `mascc task
//!   run` as a library function.
//! - **Deleting a board** (§2.12, `delete.rs`): [`Board::delete_board`] removes every record, lease, idempotency key and
//!   event of the board in one write that appends `board.deleted`; a write on a deleted board fails in its own
//!   transaction, and [`Board::exists`] reads the store each time, so a delete on one server ends the board on all.
//! - **Inboxes and attention** (§7, [`inbox`]): what each kind wakes, agreement on proposals, per-actor inboxes
//!   with read cursors and mentions ([`Board::inbox`], [`Board::ack_inbox`]), wakes coalesced per actor and thread
//!   with a debounce, digests within a budget, brakes in the post's transaction (the outcome per addressee in
//!   [`Posted::deliveries`]), read state and following per thread ([`Board::mark_read`], [`Board::follow`],
//!   [`Board::unfollow`]), and presence ([`Board::set_presence`]). Delivery itself is the host's.
//!
//! # Two layers
//!
//! The crate is the messaging core (every module but `src/work/`) and the work layer (`src/work/`), as spec/board.md
//! §1.5 draws them. The core never names a work concept; the work layer uses only the crate's public API and the
//! part API (`part.rs`): its own tables, hooks with a veto inside the core's write, its own events, inbox requests.
//! The wire carries a few work fields on core types ([`Item::task`], [`ThreadInfo::task_state`],
//! [`Filter::task_states`], [`Reply::claim_token`], [`BoardConfig::tasks`]): the core stores and passes them, the
//! work part fills and checks them. This file is the one place that names both layers: it lists the parts
//! (`parts`) and keeps the public paths. `layers.rs` (a test) holds the line.
//!
//! # Storage
//!
//! The board keeps everything in the kernel's records and one stream per board (see `store.rs` for the tables);
//! the kernel tenant is the organisation, and every key starts with `<project>|<board>`. Its component in the
//! kernel's migrations is `board`, version 1.

// The messaging core.
mod access;
mod board;
pub mod channel;
mod cursor;
mod delete;
mod edges;
mod error;
mod filter;
#[path = "events.rs"]
mod core_events;
mod ids;
#[path = "inbox/mod.rs"]
mod core_inbox;
mod items;
mod keys;
#[path = "meter.rs"]
mod core_meter;
#[path = "model.rs"]
mod core_model;
mod part;
mod schema;
mod store;

// The work layer.
mod work;

/// The board's model (§2, §3, §5.1): the core's types (`model.rs`) and the work layer's task fields
/// (`work/model.rs`), which an item carries in its `task` part-slot.
pub mod model {
    pub use crate::core_model::*;
    pub use crate::work::model::{Acceptance, Claim, Task, TaskResult, TaskState};

    /// The item kinds of this build: the core's `message` and the work layer's `task`. An open set on the wire.
    pub mod kinds {
        pub use crate::core_model::kinds::*;
        pub use crate::work::model::kinds::*;
    }
}

#[cfg(test)]
mod layers;

/// The parts of this build, in the order their hooks run.
pub(crate) fn parts() -> &'static [&'static dyn part::Part] {
    &[&work::WorkPart]
}

// The public paths of both layers: each module is the core's, with the work layer's names beside them.

/// The event log (§8): the core's ([`Event`], [`Filter`], [`Board::wait`], ...); `types` has the work layer's event
/// types beside the core's.
pub mod events {
    pub use crate::core_events::*;

    /// The event types (§8.2): the core's and the work layer's (`mascc.board.task.*`, `mascc.board.claim.*`).
    /// Changes within a major version are additive; a client ignores types it does not know.
    pub mod types {
        pub use crate::core_events::types::*;
        pub use crate::work::types::{CLAIM_EXPIRED, CLAIM_PROGRESS, CLAIM_RELEASED, CLAIM_TAKEN, TASK_ASSIGNED, TASK_READY, TASK_STATE};
    }
}

/// Inboxes and attention (§7): the core's, with the work layer's wake reasons and digest section beside its own.
pub mod inbox {
    pub use crate::core_inbox::*;

    /// The reasons of a wake (§7.5): the core's and the work layer's (`brief`, `task`). An open set on the wire.
    pub mod reasons {
        pub use crate::core_inbox::reasons::*;
        pub use crate::work::reasons::*;
    }

    /// The names of a digest's sections, in their order (§7.6).
    pub mod sections {
        pub use crate::core_inbox::sections::*;
        pub use crate::work::SECTION_TASKS as TASKS;
        /// Every section, in its order: the core's, with the work layer's between the addressed items and the
        /// followed threads.
        pub const ALL: [&str; 4] = [ADDRESSED, TASKS, FOLLOWING, EVIDENCE_NOTES];
    }
}

/// Metering (§9.5): the core's counters and the work layer's.
pub mod meter {
    pub use crate::core_meter::*;
    pub use crate::work::CLAIMS_TAKEN;
}

/// The limits of items, typed data and `Wait` (§3, §3.6, §8.5) the board enforces: what a server reports in `Open`'s
/// `limits`, with [`TaskSettings`] and [`InboxSettings`].
pub mod limits {
    pub use crate::events::MAX_WAIT;
    pub use crate::items::{MAX_LABELS, MAX_REFS, MAX_TEXT};
    pub use crate::schema::{MAX_BLOCKS, MAX_BLOCK_BYTES};
}

pub use access::{check_board, grant_id, Caller, Explanation, GrantEntry, DECIDED_BY_DEFAULT, DECIDED_BY_DIRECT, DECIDED_BY_TOKEN};
pub use board::{Board, BoardAddress, BoardConfig, MAIN};
pub use cursor::{Cursor, START as CURSOR_START};
pub use error::{BoardError, Code, Details, Result};
pub use filter::{ItemFilter, MAX_FILTER_ENTRIES};
pub use events::{Event, Events, EventsOptions, Filter, Streamed, WaitOptions, Waited};
pub use inbox::threads::{Following, ThreadRead};
pub use inbox::{Acked, Delivery, DeliveryOutcome, Digest, DigestRest, DigestSection, Inbox, InboxAck, InboxRequest, InboxSettings, Presence, PresenceInfo, ReadCursor, Request, RequestReply, Wake};
pub use items::{Edit, LabelChange, LabelExpectation, Post, Posted, ReadAnswer, ReadRequest, Reply, Scope, ThreadsAnswer, ThreadsRequest, WriteOptions, RESERVED_LABEL_PREFIX};
pub use keys::{key_of, parse_key};
pub use meter::Meter;
pub use model::{message_kinds, Actor, ChannelInfo, DataBlock, Item, Reaction, Ref, Schema, ThreadInfo, Tier};
pub use edges::{Edge, EdgeType, UnlinkBy, Unlinked};
pub use store::Header;
pub use work::claims::{ClaimRequest, ClaimTarget, Claimed, Reaper, Renew, Renewed, MAX_PROGRESS};
pub use work::model::{kinds as work_kinds, Acceptance, Claim, Task, TaskResult, TaskState};
pub use work::run::{run, OnLost, RunContext, RunOptions, RunOutcome};
pub use work::tasks::{
    state_word, AskDraft, AssignTask, Blocked, PlanRequest, Planned, PlannedEdge, PlannedTask, Settled, TaskCreated, TaskDraft, TaskQuery, TaskSettings, LABEL_HOLDER, LABEL_TASK,
};

/// The identity types a caller needs.
pub use mascc_identity::{BoardName, Capabilities, Grant, Pattern, Principal, ProfileName, Subject, Verb, Verbs};
