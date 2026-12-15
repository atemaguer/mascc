//! mascc-stig-core: the types, findings, the policy (parsing, `rules`, `isolation`), diagnostics and SARIF, and the workspace
//! model (`workspace`: the `WorkspaceKind` contract and the registry of kinds), and traced access (`trace`: the optional
//! capability, and a parser of strace's output), and a file's identity (`fsid`). No I/O beyond reading policy files and
//! file metadata.

pub mod agent;
pub mod clock;
pub mod diagnostic;
pub mod env;
pub mod fsid;
pub mod home;
pub mod json;
pub mod linediff;
pub mod live;
pub mod patch;
pub mod policy;
pub mod ranges;
pub mod rules;
pub mod trace;
pub mod types;
pub mod workspace;

pub use workspace::{this_machine, Workspace, WorkspaceKind};
pub use policy::{default_policy, load_policy, Policy, PolicyError};
pub use types::{
    AccessMode, AccessRecord, AccessRow, CallEnd, CallPre, CallRow, Coverage, FileSnap, Finding, FoundCall, NewNotification, NotificationRow, PreState,
    RawPayload, ResourceKey, ResourceRow, SessionRow, Severity, TxnEventRow, TxnRow, WorkspaceRow,
};
