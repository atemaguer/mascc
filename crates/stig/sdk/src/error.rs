//! Errors. A harness acts on [`Error::code`]: the nine
//! `MasccError` codes of spec/sdk.md, as unchanged strings ([`ErrorCode::as_str`]).

use std::fmt;

pub use mascc_stig_core::PolicyError;

/// The codes of `MasccError` (spec/sdk.md, "MasccError codes"). [`ErrorCode::as_str`] gives the contract's string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// `open`: the directory is not inside a git repository.
    NotARepository,
    /// `open`: mascc is not enabled for the repository and `create` is false.
    NotEnabled,
    /// `begin`: the directory is not inside a workspace of the opened repository.
    NotAWorkspace,
    /// `validate`, `commit`, `prepare`: no integration branch found.
    NoTarget,
    /// `commit`, `prepare`, `abort`: no open transaction in the workspace.
    NoTransaction,
    /// Every call after `close()`.
    Closed,
    /// `read`: `warn.uncommitted` is false.
    UncommittedOff,
    /// `read`: an isolation other than `read-uncommitted`.
    Unsupported,
    /// `sync`, `validate`, `prepare`, `commit`: the workspace's git link is broken (its git dir gone, a folder of
    /// another repository, its branch gone, or no history shared with the target).
    WorkspaceBroken,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 9] = [
        ErrorCode::NotARepository,
        ErrorCode::NotEnabled,
        ErrorCode::NotAWorkspace,
        ErrorCode::NoTarget,
        ErrorCode::NoTransaction,
        ErrorCode::Closed,
        ErrorCode::UncommittedOff,
        ErrorCode::Unsupported,
        ErrorCode::WorkspaceBroken,
    ];

    /// The code as the contract spells it (`not-a-repository`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NotARepository => "not-a-repository",
            ErrorCode::NotEnabled => "not-enabled",
            ErrorCode::NotAWorkspace => "not-a-workspace",
            ErrorCode::NoTarget => "no-target",
            ErrorCode::NoTransaction => "no-transaction",
            ErrorCode::Closed => "closed",
            ErrorCode::UncommittedOff => "uncommitted-off",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::WorkspaceBroken => "workspace-broken",
        }
    }

    /// The code of a contract string (as a daemon client receives it).
    pub fn parse(s: &str) -> Option<ErrorCode> {
        ErrorCode::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error the harness can act on: `code` says which (src/sdk.ts MasccError).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasccError {
    pub code: ErrorCode,
    pub message: String,
}

impl fmt::Display for MasccError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MasccError {}

/// What an SDK call can fail with: a [`MasccError`] (with a code), a [`PolicyError`] (an invalid policy file or
/// object; the message names the file and key, as the CLI does), or an internal failure (a git command or the store),
/// the TypeScript build's plain `Error`.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Mascc(MasccError),
    Policy(PolicyError),
    Internal(String),
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Error {
        Error::Mascc(MasccError { code, message: message.into() })
    }

    /// The `MasccError` code, if it is one.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Error::Mascc(e) => Some(e.code),
            _ => None,
        }
    }

    pub fn is_policy(&self) -> bool {
        matches!(self, Error::Policy(_))
    }

    pub(crate) fn closed() -> Error {
        Error::new(ErrorCode::Closed, "this mascc instance is closed")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Mascc(e) => write!(f, "{e}"),
            Error::Policy(e) => write!(f, "{e}"),
            Error::Internal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

impl From<MasccError> for Error {
    fn from(e: MasccError) -> Self {
        Error::Mascc(e)
    }
}

impl From<PolicyError> for Error {
    fn from(e: PolicyError) -> Self {
        Error::Policy(e)
    }
}

impl From<mascc_stig_store::StoreError> for Error {
    fn from(e: mascc_stig_store::StoreError) -> Self {
        Error::Internal(e.to_string())
    }
}

impl From<mascc_stig_check::Error> for Error {
    fn from(e: mascc_stig_check::Error) -> Self {
        match e {
            mascc_stig_check::Error::Policy(p) => Error::Policy(p),
            other => Error::Internal(other.to_string()),
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Internal(format!("mascc-stig-sdk: unexpected JSON shape: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
