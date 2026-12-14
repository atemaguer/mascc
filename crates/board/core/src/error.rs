//! The board's errors (spec/board.md §11): a code to act on, a finer reason, a message for people, the next thing to
//! do, the tenant's revision when it failed, and the fields of its code.

use std::collections::BTreeMap;
use std::fmt;

pub type Result<T, E = BoardError> = std::result::Result<T, E>;

/// The codes of §11. Act on the code and the reason, never on the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Code {
    Invalid,
    NotFound,
    Conflict,
    ClaimLost,
    NotClaimable,
    WrongState,
    Terminal,
    Cycle,
    Compacted,
    Unauthenticated,
    Forbidden,
    Exhausted,
    Unsupported,
    Unavailable,
    Internal,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Invalid => "invalid",
            Code::NotFound => "not-found",
            Code::Conflict => "conflict",
            Code::ClaimLost => "claim-lost",
            Code::NotClaimable => "not-claimable",
            Code::WrongState => "wrong-state",
            Code::Terminal => "terminal",
            Code::Cycle => "cycle",
            Code::Compacted => "compacted",
            Code::Unauthenticated => "unauthenticated",
            Code::Forbidden => "forbidden",
            Code::Exhausted => "exhausted",
            Code::Unsupported => "unsupported",
            Code::Unavailable => "unavailable",
            Code::Internal => "internal",
        }
    }

    /// What to do next, one sentence (§11's last column).
    pub fn next(self) -> &'static str {
        match self {
            Code::Invalid => "Fix the request: the message names the field, limit or schema path.",
            Code::NotFound => "Check the id; Read or ListTasks to find it.",
            Code::Conflict => "Read the current state and decide again; for a reused idempotency key, use a new key.",
            Code::ClaimLost => "Stop working on the task; read its thread; claim again only if it is ready.",
            Code::NotClaimable => "ReadyTasks, or Wait for task.ready.",
            Code::WrongState => "Read the task; the transition table is spec/board.md §5.3.",
            Code::Terminal => "Create a follow-up task with a supersedes or discovered-from edge.",
            Code::Cycle => "Remove an edge of the path, or link differently.",
            Code::Compacted => "Take a snapshot (Read, ListTasks, Inbox), then continue from its cursor.",
            Code::Unauthenticated => "Get a fresh token.",
            Code::Forbidden => "ExplainGrant; ask a manager of the board for the grant.",
            Code::Exhausted => "Wait retry_after_ms, then retry with the same idempotency key.",
            Code::Unsupported => "Do without it, or use a server that has it.",
            Code::Unavailable => "Retry with the same idempotency key.",
            Code::Internal => "Report it; retry with the same idempotency key.",
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The fields a code carries (§11), as in `mascc.board.v1.BoardError`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    pub current_revision: Option<u64>,
    /// `conflict` reason `newer`: the ids of the items posted since the condition's cursor (at most 16).
    pub newer: Vec<String>,
    /// `conflict` reason `label-mismatch`: the item's current values of the expected keys (absent: unset).
    pub labels: BTreeMap<String, String>,
    pub holder: Option<String>,
    pub state: Option<String>,
    pub path: Vec<String>,
    pub oldest_cursor: Option<String>,
    pub verb: Option<String>,
    pub channel: Option<String>,
    pub decided_by: Option<String>,
    /// `forbidden`: what decided, as the wire names it (see [`crate::Explanation::decided_id`]).
    pub decided_by_id: Option<String>,
    pub retry_after_ms: Option<i64>,
    /// What to do next, when this error knows better than its code's sentence ([`Code::next`]).
    pub next: Option<String>,
}

/// A failed board call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardError {
    pub code: Code,
    /// The finer cause (`reserved-label`, `newer`, ...), if the code has reasons.
    pub reason: Option<String>,
    pub message: String,
    /// The tenant's revision when the call failed (0 if it could not be read).
    pub revision: u64,
    /// The fields of its code (boxed: errors stay small).
    pub details: Box<Details>,
}

impl BoardError {
    pub fn new(code: Code, reason: Option<&str>, message: impl Into<String>) -> BoardError {
        BoardError { code, reason: reason.map(str::to_string), message: message.into(), revision: 0, details: Box::default() }
    }

    pub fn invalid(reason: &str, message: impl Into<String>) -> BoardError {
        BoardError::new(Code::Invalid, Some(reason), message)
    }

    /// `invalid` reason `field`, the message naming the field.
    pub fn field(message: impl Into<String>) -> BoardError {
        BoardError::invalid("field", message)
    }

    pub fn too_large(message: impl Into<String>) -> BoardError {
        BoardError::invalid("too-large", message)
    }

    pub fn not_found(reason: &str, message: impl Into<String>) -> BoardError {
        BoardError::new(Code::NotFound, Some(reason), message)
    }

    pub fn conflict(reason: &str, message: impl Into<String>) -> BoardError {
        BoardError::new(Code::Conflict, Some(reason), message)
    }

    pub fn internal(message: impl Into<String>) -> BoardError {
        BoardError::new(Code::Internal, None, message)
    }

    pub fn with(mut self, f: impl FnOnce(&mut Details)) -> BoardError {
        f(&mut self.details);
        self
    }

    /// What to do next: this error's own sentence, else its code's.
    pub fn next(&self) -> &str {
        self.details.next.as_deref().unwrap_or(self.code.next())
    }

    pub fn is(&self, code: Code, reason: &str) -> bool {
        self.code == code && self.reason.as_deref() == Some(reason)
    }
}

impl fmt::Display for BoardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.reason {
            Some(r) => write!(f, "{} ({r}): {}", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for BoardError {}

/// A kernel error as a board error. A board error raised inside a write transaction comes back as itself.
impl From<mascc_kernel::Error> for BoardError {
    fn from(e: mascc_kernel::Error) -> BoardError {
        use mascc_kernel::Error as K;
        match e {
            K::Caller(inner) => match inner.downcast::<BoardError>() {
                Ok(b) => *b,
                Err(other) => BoardError::internal(other.to_string()),
            },
            K::Busy { .. } => BoardError::new(Code::Unavailable, Some("store"), e.to_string()),
            // The oldest cursor is filled in by the board, which knows its tag (`Board::kernel_err`).
            K::Compacted { oldest, .. } => BoardError::new(Code::Compacted, None, format!("the cursor is behind the log's retention; the oldest revision kept is {oldest}")),
            K::NewerComponent { .. } => BoardError::new(Code::Unsupported, Some("backend"), e.to_string()),
            // The database unreachable or the connection lost (no SQL state: not the database refusing a statement):
            // try again, as for a busy store.
            #[cfg(feature = "postgres")]
            K::Postgres(ref pe) if pe.code().is_none() => BoardError::new(Code::Unavailable, Some("store"), format!("the database: {e}")),
            other => BoardError::internal(other.to_string()),
        }
    }
}

/// A board error raised inside a kernel write transaction (it rolls the transaction back).
pub(crate) fn abort(e: BoardError) -> mascc_kernel::Error {
    mascc_kernel::Error::caller(e)
}
