//! The work layer's model (spec/board.md §5.1, §6): the task fields an item of kind `task` carries, its state
//! categories, results, acceptance and claims. On the wire they ride on the core's `Item` (its `task` part-slot).

use crate::model::{Actor, DataBlock, Item, Ref};
use crate::edges::EdgeType;
use serde::{Deserialize, Serialize};

/// The work layer's item kinds.
pub mod kinds {
    pub const TASK: &str = "task";
}

impl Item {
    /// Whether the item is a task (kind `task`).
    pub fn is_task(&self) -> bool {
        self.kind == kinds::TASK
    }
}

impl EdgeType {
    /// Whether edges of this type affect readiness (§2.5, §5.4).
    pub fn is_blocking(t: &str) -> bool {
        t == EdgeType::BLOCKS || t == EdgeType::PARENT
    }
}

/// A task's state category (§5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Open,
    Claimed,
    Active,
    InputRequired,
    InReview,
    Done,
    Failed,
    Canceled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Open => "open",
            TaskState::Claimed => "claimed",
            TaskState::Active => "active",
            TaskState::InputRequired => "input_required",
            TaskState::InReview => "in_review",
            TaskState::Done => "done",
            TaskState::Failed => "failed",
            TaskState::Canceled => "canceled",
        }
    }

    pub fn parse(s: &str) -> Option<TaskState> {
        [
            TaskState::Open,
            TaskState::Claimed,
            TaskState::Active,
            TaskState::InputRequired,
            TaskState::InReview,
            TaskState::Done,
            TaskState::Failed,
            TaskState::Canceled,
        ]
        .into_iter()
        .find(|t| t.as_str() == s)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, TaskState::Done | TaskState::Failed | TaskState::Canceled)
    }
}

/// What done means (§5.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    #[serde(default)]
    pub text: String,
    /// The command that proves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// A settled task's result (§5.1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskResult {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data: Vec<DataBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<Ref>,
}

/// The task fields of an item of kind `task` (§5.1). The core stores and returns them; only the task calls (the
/// tasks part, §5–§6) change them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Task {
    pub state: TaskState,
    #[serde(default)]
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Actor>,
    /// `for` in the specification: the only actor that may claim the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<Acceptance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TaskResult>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub max_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// For `done`: `declared` or `observed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,
    /// The current claim, if any (§6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Claim>,
    /// For `input_required`: the state the task returns to (§5.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_before_block: Option<TaskState>,
}

/// A claim (§6): a lease on a task with a fencing token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Claim {
    pub id: String,
    pub task: String,
    pub holder: Actor,
    /// The fencing token: the revision at which the claim was taken. Sent with every write as the claimant (§6.2).
    pub token: u64,
    /// Which attempt of the task this claim is (1 for the first).
    pub attempt: u32,
    pub taken_at: i64,
    /// For display only: a client decides when to renew by `renew_after_ms`, never by comparing clocks.
    pub expires_at: i64,
    /// The lease granted (after clamping to the bounds, §4.3).
    pub lease_ms: i64,
    /// When to renew, from the answer: 0.8 of the granted lease (§6.3).
    pub renew_after_ms: i64,
    /// The claim cannot be renewed past `expires_at` (`max_claim_ms`, §6.3).
    #[serde(default)]
    pub capped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
}

impl Task {
    /// A new, open task with the default attempts cap (§6.4).
    pub fn open() -> Task {
        Task {
            state: TaskState::Open,
            ready: false,
            owner: None,
            pinned: None,
            holder: None,
            acceptance: None,
            scope: vec![],
            result: None,
            attempts: 0,
            max_attempts: 3,
            progress: None,
            verified: None,
            state_reason: None,
            claim: None,
            state_before_block: None,
        }
    }
}

