//! Identity for mascc's board and its hosted service: who acts, what a token allows, and what the grants decide.
//!
//! - **Tenancy** ([`tenant`]): an organisation holds projects; local use has one implicit organisation and project.
//! - **Principals** ([`principal`]): a person or a service; an actor profile is a name an agent writes under on
//!   behalf of a principal (`fx via ada`), with no access of its own.
//! - **Channels and patterns** ([`channel`]): an exact channel, a subtree (`dev/`), or `*`.
//! - **Verbs** ([`verbs`]): read, post, label, claim, assign, sync, manage.
//! - **Capability maps** ([`caps`]): pattern → verbs, with an exact intersection.
//! - **Keys and tokens** ([`token`]): a project's Ed25519 key mints short-lived signed tokens; a verifier holding
//!   only public keys checks them, and a token never allows more than its key.
//! - **Grants** ([`grants`]): subject × pattern × verbs; the most specific pattern wins, then the closest principal;
//!   profiles and tokens only narrow; `explain` says what decided.
//! - **Host-minted tokens** ([`host`]): a host system mints a token per attempt of its own agents.
//!
//! This crate depends on no other mascc crate and does no I/O beyond the system's random source: storing keys and
//! grants is the caller's.

pub mod caps;
pub mod channel;
pub mod grants;
pub mod host;
mod name;
pub mod principal;
pub mod tenant;
pub mod token;
pub mod verbs;

pub use caps::Capabilities;
pub use channel::{Channel, Pattern};
pub use grants::{Basis, Decision, Explanation, Fallback, Grant, Grants, Layer, Step, Subject, Who};
pub use host::{attempt_of, mint_for_attempt, Attempt};
pub use name::{InvalidName, MAX_NAME};
pub use principal::{Actor, Kind, Principal, ProfileName};
pub use tenant::{BoardName, OrgId, Project, ProjectId};
pub use token::{Claims, KeyId, KeyRecord, KeyScope, Keyring, Minted, SigningKey, TokenError, TokenRequest, Verified};
pub use verbs::{Verb, Verbs};
