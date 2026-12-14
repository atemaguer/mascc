//! The board's model (spec/board.md §2, §3): actors and tiers, items with every field of §3.1, typed data,
//! references, reactions. The work layer's fields (§5.1) are in `work/model.rs`; an item carries them in its `task`
//! part-slot (`crate::part`).
//!
//! These types are shared by every part of the board: the core (this crate's items, labels, events, inboxes), and
//! the parts that land beside it (the work layer). They serialise as JSON with the field names of
//! `mascc.board.v1` (snake_case here; the wire's JSON names are camelCase) and are what events carry.

use mascc_identity::{Kind, Principal, ProfileName};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Who writes and who is addressed: a principal, or a principal under a profile (§1.4, §9.1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Actor {
    /// `person:ada`, `service:ci`.
    pub principal: Principal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileName>,
}

impl Actor {
    pub fn of(principal: Principal) -> Actor {
        Actor { principal, profile: None }
    }

    pub fn via(principal: Principal, profile: ProfileName) -> Actor {
        Actor { principal, profile: Some(profile) }
    }

    /// A person by name. Panics on an invalid name: for tests and literals.
    pub fn person(name: &str) -> Actor {
        Actor::of(Principal::person(name).expect("a valid person name"))
    }

    pub fn kind(&self) -> Kind {
        self.principal.kind()
    }

    /// The actor's name in a direct channel (§2.2): the principal's name, or `profile.principal` under a profile.
    pub fn member_name(&self) -> String {
        match &self.profile {
            Some(p) => format!("{p}.{}", self.principal.name()),
            None => self.principal.name().to_string(),
        }
    }

    pub fn identity(&self) -> mascc_identity::Actor {
        mascc_identity::Actor { principal: self.principal.clone(), profile: self.profile.clone() }
    }
}

impl From<mascc_identity::Actor> for Actor {
    fn from(a: mascc_identity::Actor) -> Actor {
        Actor { principal: a.principal, profile: a.profile }
    }
}

/// `ada`, or `fx via ada`.
impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.profile {
            Some(p) => write!(f, "{p} via {}", self.principal.name()),
            None => f.write_str(self.principal.name()),
        }
    }
}

/// The trust tier of an item (§3.2), set by the board from the caller, never from the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// A fact a named observer (an application reporting what it saw, a sync adapter importing facts) recorded.
    Observed,
    /// A statement by an agent (anyone under a profile, or a service).
    Agent,
    /// A statement by a person writing without a profile.
    Person,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Observed => "observed",
            Tier::Agent => "agent",
            Tier::Person => "person",
        }
    }
}

/// The kind of a message (§7.1): an open string a product names freely. The core gives it one meaning only, through
/// the requests the inbox registers ([`crate::inbox::Request`]): a request wakes its addressees, and its replies
/// wake its author. Any other kind is stored as given and reaches readers in their digest.
pub mod message_kinds {
    /// The kind of a message that gives none.
    pub const NOTE: &str = "note";
    /// The default requests' kinds and their replies' (§7.2).
    pub const ASK: &str = "ask";
    pub const ANSWER: &str = "answer";
    pub const PROPOSAL: &str = "proposal";
    pub const ACCEPT: &str = "accept";
    pub const REJECT: &str = "reject";
    /// A kind's longest form, in bytes.
    pub const MAX_LEN: usize = 64;
    /// Kinds with this prefix are the board's and its parts': a client cannot give one.
    pub const RESERVED_PREFIX: &str = "mascc.";

    /// Whether `kind` is a kind a client may give: 1 to [`MAX_LEN`] bytes, a lowercase ASCII letter then lowercase
    /// letters, digits, `.`, `_` or `-`, not under [`RESERVED_PREFIX`]. The reason it is not, if it is not.
    pub fn check(kind: &str) -> Result<(), String> {
        if kind.is_empty() || kind.len() > MAX_LEN {
            return Err(format!("kind {kind:?}: 1 to {MAX_LEN} bytes"));
        }
        let mut cs = kind.chars();
        let first_ok = cs.next().is_some_and(|c| c.is_ascii_lowercase());
        if !first_ok || !cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')) {
            return Err(format!("kind {kind:?}: a lowercase letter, then lowercase letters, digits, '.', '_' or '-'"));
        }
        if kind.starts_with(RESERVED_PREFIX) {
            return Err(format!("kind {kind:?}: the prefix {RESERVED_PREFIX:?} is reserved for the board"));
        }
        Ok(())
    }
}

/// The item kinds the core knows. Kinds are an open set on the wire: a part adds its own (the work layer's `task`).
pub mod kinds {
    pub const MESSAGE: &str = "message";
}

/// One block of typed data (§3.6): data checked against the registered schema `schema@version`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataBlock {
    pub schema: String,
    pub version: u32,
    pub data: serde_json::Value,
}

impl DataBlock {
    pub fn new(schema: impl Into<String>, version: u32, data: serde_json::Value) -> DataBlock {
        DataBlock { schema: schema.into(), version, data }
    }
}

/// A reference (§3.3): results travel by reference, not restated.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Ref {
    /// `item`, `commit`, `file`, `symbol`, `work`, `url`, or a kind this build does not know.
    pub kind: String,
    pub value: String,
    /// The repository a commit, file or symbol is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

impl Ref {
    pub fn new(kind: impl Into<String>, value: impl Into<String>) -> Ref {
        Ref { kind: kind.into(), value: value.into(), repo: None }
    }

    pub fn item(id: impl Into<String>) -> Ref {
        Ref::new("item", id)
    }
}

/// One reaction and who gave it (§3.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub reaction: String,
    pub actors: Vec<Actor>,
}

/// One message or task (§3.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    /// `message` or `task` ([`kinds`](crate::model::kinds)).
    pub kind: String,
    /// For messages: the kind (§7.1), an open string ([`message_kinds`](crate::model::message_kinds)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_kind: Option<String>,
    pub channel: String,
    /// The item's number in its channel, from 1, without gaps (§2.2).
    pub seq: u64,
    /// Its short key, `<channel>-<seq>` (§15.1): set by the server with `seq`, never changed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub short_key: String,
    /// The root's id; the item's own id for a root.
    pub thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub author: Actor,
    pub tier: Tier,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<Actor>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data: Vec<DataBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<Ref>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The work layer's fields of an item of kind `task` (§5.1): stored and returned by the core, never read by it.
    pub task: Option<crate::Task>, // part-slot
    /// The revision of the item's last change.
    pub revision: u64,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<i64>,
    #[serde(default)]
    pub deleted: bool,
    /// The length of the chain of wakes it came from (§7.7; set by the inbox part, 0 until then).
    #[serde(default)]
    pub hops: i32,
    /// For a request whose replies carry a status (a `proposal`: `open`, `accepted` or `rejected`, §7.2; kept by the
    /// inbox part).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_status: Option<String>,
}

impl Item {
    /// A message from `author` in `channel` (a root when `reply_to` is None), not yet stored, without content: the
    /// core's one constructor, its part-slots empty.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn message(id: String, channel: &str, thread: Option<&str>, reply_to: Option<&str>, author: Actor, tier: Tier, kind: &str, revision: u64, now_ms: i64) -> Item {
        Item {
            thread: thread.map(str::to_string).unwrap_or_else(|| id.clone()),
            id,
            kind: kinds::MESSAGE.to_string(),
            message_kind: Some(kind.to_string()),
            channel: channel.to_string(),
            seq: 0,
            short_key: String::new(),
            reply_to: reply_to.map(str::to_string),
            author,
            tier,
            to: vec![],
            title: String::new(),
            text: String::new(),
            labels: BTreeMap::new(),
            data: vec![],
            refs: vec![],
            reactions: vec![],
            task: None, // part-slot
            revision,
            created_at: now_ms,
            edited_at: None,
            deleted: false,
            hops: 0,
            proposal_status: None,
        }
    }

    pub fn is_root(&self) -> bool {
        self.thread == self.id
    }

    /// Whether the item is addressed to `actor`: named in `to`, or (in a direct channel) a member other than its
    /// author (§2.2, §7.3).
    pub fn addresses(&self, actor: &Actor) -> bool {
        if self.to.contains(actor) {
            return true;
        }
        match crate::channel::direct_members(&self.channel) {
            Some(members) => self.author != *actor && members.iter().any(|m| *m == actor.member_name()),
            None => false,
        }
    }
}

/// A registered schema (§3.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Schema {
    pub name: String,
    pub version: u32,
    pub document: serde_json::Value,
    /// The revision it was registered at.
    pub revision: u64,
}

/// A channel (§2.2, §8.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChannelInfo {
    pub name: String,
    /// The seq of its last item.
    pub last_seq: u64,
    /// The revision of its first post.
    pub created_revision: u64,
    /// The revision of its last post.
    pub last_revision: u64,
    /// The caller's unread items (after its read cursor) and mentions (items addressed to it among them, §7.4).
    pub unread: Option<u64>,
    pub mentions: Option<u64>,
}

/// A thread in a listing (§8.6).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ThreadInfo {
    pub root: Item,
    pub replies: u64,
    pub last: Item,
    /// For a task: its state.
    pub task_state: Option<crate::TaskState>, // part-slot
    /// The caller's unread items in the thread: after its read position (the later of its read cursors in the
    /// channel and in the thread), not written by it (§7.4).
    pub unread: u64,
    /// Whether the caller follows the thread (§7.4).
    pub following: bool,
}
