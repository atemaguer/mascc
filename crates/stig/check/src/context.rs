//! The repository an analysis runs in (mascc-stig-git's RepoContext, re-exported), and the analysis error.

pub use mascc_stig_git::gitinfo::RepoInfo;
/// The one `RepoContext` (mascc-stig-git's).
pub use mascc_stig_git::RepoContext;

/// An analysis error: what the TypeScript build throws.
#[derive(Debug)]
pub enum Error {
    Store(mascc_stig_store::StoreError),
    Policy(mascc_stig_core::PolicyError),
    Git(mascc_stig_git::git::GitError),
    Msg(String),
    /// A landing with `expect_tip` found the target at another tip (`tip`: the current one, None if the branch is
    /// gone). Nothing was recorded and the target was not moved.
    Conflict { target: String, tip: Option<String> },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Store(e) => write!(f, "{e}"),
            Error::Policy(e) => write!(f, "{e}"),
            Error::Git(e) => write!(f, "{e}"),
            Error::Msg(m) => f.write_str(m),
            Error::Conflict { target, tip } => write!(f, "{target} moved: its tip is {} now", tip.as_deref().unwrap_or("(none)")),
        }
    }
}

impl std::error::Error for Error {}

impl From<mascc_stig_store::StoreError> for Error {
    fn from(e: mascc_stig_store::StoreError) -> Self {
        Error::Store(e)
    }
}
impl From<mascc_stig_store::rusqlite::Error> for Error {
    fn from(e: mascc_stig_store::rusqlite::Error) -> Self {
        Error::Store(e.into())
    }
}
impl From<mascc_stig_core::PolicyError> for Error {
    fn from(e: mascc_stig_core::PolicyError) -> Self {
        Error::Policy(e)
    }
}
impl From<mascc_stig_git::git::GitError> for Error {
    fn from(e: mascc_stig_git::git::GitError) -> Self {
        Error::Git(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
