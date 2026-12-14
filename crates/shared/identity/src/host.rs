//! Tokens a host system mints for its own agents.
//!
//! A host system (SuperTag, Workbench, a custom harness) keeps its own identities: its agents, their sessions, the
//! attempts it runs. It does not register each one with the board. Instead the project gives the host a key of its
//! own, scoped to what the host may hand out at most (its team's channels, say), for the host's service principal
//! only, with a short longest lifetime. The host mints one token per attempt:
//!
//! - the principal is the host (`service:supertag`), so grants to the host apply, and nothing beyond them;
//! - the profile is the agent's name in the host (`fixer-3`), so the board shows `fixer-3 via supertag` and grants
//!   to that profile can narrow it further;
//! - the capabilities are the channels the attempt works in, intersected with the key's scope;
//! - the expiry is the attempt's end: when the attempt ends, so does its access;
//! - `ext` carries the host's own ids (`attempt`, `session`, …), signed, so the board can record them beside every
//!   item the agent writes without knowing what they mean.
//!
//! The board holds only the key's public record and checks every call with [`crate::Grants::check`]. No credential
//! enters the agent's sandbox: the host keeps the token outside (its proxy or its side of the adapter) and adds it to
//! the agent's calls.
//!
//! ```
//! use mascc_identity::*;
//!
//! // Once, by the project's owner: a key for SuperTag, for its own principal, at most its team's channels.
//! let supertag = Principal::service("supertag")?;
//! let scope = KeyScope::new(Capabilities::parse("team/alpha/=read,post,label,claim;direct/=read,post")?)
//!     .for_principals([supertag.clone()])
//!     .max_ttl(4 * 3600);
//! let key = SigningKey::generate(Project::local(), scope)?;
//! let record = key.record(); // given to the board; the key itself stays with SuperTag
//!
//! // SuperTag, for each Task Attempt it starts:
//! let now = 1_800_000_000;
//! let attempt = Attempt::new(supertag.clone(), ProfileName::new("fixer-3")?, "att_7f2c", now + 45 * 60)
//!     .caps(Capabilities::parse("team/alpha/=read,post,claim")?)
//!     .ext("session", "ses_19");
//! let minted = mint_for_attempt(&key, &attempt, now)?;
//!
//! // The board, on each call the agent makes:
//! let mut keys = Keyring::new();
//! keys.add(record);
//! let v = keys.verify_at(&minted.token, now + 60)?;
//! assert_eq!(v.actor().to_string(), "fixer-3 via supertag");
//! assert_eq!(attempt_of(&v), Some("att_7f2c"));
//! let grants = Grants::local();
//! assert!(grants.check(&v, &Channel::new("team/alpha/tasks")?, Verb::Claim).allowed);
//! assert!(!grants.check(&v, &Channel::new("team/beta")?, Verb::Read).allowed);
//! assert!(!grants.check(&v, &Channel::new("team/alpha")?, Verb::Manage).allowed);
//!
//! // When the attempt ends, the token does too.
//! assert_eq!(keys.verify_at(&minted.token, now + 46 * 60).unwrap_err(), TokenError::Expired);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use crate::caps::Capabilities;
use crate::principal::{Principal, ProfileName};
use crate::tenant::BoardName;
use crate::token::{Minted, SigningKey, TokenError, TokenRequest, Verified};
use std::collections::{BTreeMap, BTreeSet};

/// The `ext` key of the attempt's id.
pub const ATTEMPT: &str = "attempt";

/// One attempt of a host system's: who runs it, under what name, until when, on which channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// The host's service principal.
    pub host: Principal,
    /// The agent's name in the host.
    pub agent: ProfileName,
    /// The host's id of the attempt.
    pub id: String,
    /// When the attempt ends, seconds since the epoch.
    pub ends_at: u64,
    /// The channels it works in (default: everything the key allows).
    pub caps: Capabilities,
    /// The boards it works on (default: every board of the project).
    pub boards: Option<BTreeSet<BoardName>>,
    /// More of the host's own ids.
    pub ext: BTreeMap<String, String>,
}

impl Attempt {
    pub fn new(host: Principal, agent: ProfileName, id: impl Into<String>, ends_at: u64) -> Attempt {
        Attempt { host, agent, id: id.into(), ends_at, caps: Capabilities::all(), boards: None, ext: BTreeMap::new() }
    }

    pub fn caps(mut self, caps: Capabilities) -> Attempt {
        self.caps = caps;
        self
    }

    /// Limit it to this board too (the first call limits it to this board alone).
    pub fn board(mut self, b: BoardName) -> Attempt {
        self.boards.get_or_insert_with(BTreeSet::new).insert(b);
        self
    }

    pub fn ext(mut self, k: impl Into<String>, v: impl Into<String>) -> Attempt {
        self.ext.insert(k.into(), v.into());
        self
    }
}

/// Mint the token of an attempt at `now`: it expires when the attempt ends. An attempt that ends later than the
/// key's longest lifetime allows is refused ([`TokenError::LifetimeTooLong`]): the host mints a new token before
/// the first expires.
pub fn mint_for_attempt(key: &SigningKey, a: &Attempt, now: u64) -> Result<Minted, TokenError> {
    if a.ends_at <= now {
        return Err(TokenError::Expired);
    }
    let mut req = TokenRequest::new(a.host.clone(), a.caps.clone(), a.ends_at - now).profile(a.agent.clone());
    req.boards = a.boards.clone();
    req.ext = a.ext.clone();
    req.ext.insert(ATTEMPT.into(), a.id.clone());
    key.mint(&req, now)
}

/// The host's attempt id of a verified token, if it is an attempt's.
pub fn attempt_of(v: &Verified) -> Option<&str> {
    v.claims.ext.get(ATTEMPT).map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::Channel;
    use crate::grants::{Grant, Grants, Layer, Subject};
    use crate::tenant::Project;
    use crate::token::{KeyId, KeyScope, Keyring};
    use crate::verbs::{Verb, Verbs};

    const T0: u64 = 1_800_000_000;

    fn ch(s: &str) -> Channel {
        Channel::new(s).unwrap()
    }

    fn setup() -> (SigningKey, Keyring, Principal) {
        let st = Principal::service("supertag").unwrap();
        let scope = KeyScope::new(Capabilities::parse("team/alpha/=read,post,label,claim").unwrap()).for_principals([st.clone()]).max_ttl(3600);
        let key = SigningKey::from_seed(KeyId::new("supertag-1").unwrap(), Project::local(), scope, [5; 32]).unwrap();
        let mut r = Keyring::new();
        r.add(key.record());
        (key, r, st)
    }

    #[test]
    fn an_attempts_token_is_the_host_under_the_agents_name_until_the_attempt_ends() {
        let (key, r, st) = setup();
        let a = Attempt::new(st.clone(), ProfileName::new("fixer-3").unwrap(), "att_1", T0 + 600).ext("session", "ses_9");
        let m = mint_for_attempt(&key, &a, T0).unwrap();
        let v = r.verify_at(&m.token, T0).unwrap();
        assert_eq!(v.claims.principal, st);
        assert_eq!(v.actor().to_string(), "fixer-3 via supertag");
        assert_eq!(attempt_of(&v), Some("att_1"));
        assert_eq!(v.claims.ext["session"], "ses_9");
        assert_eq!(v.claims.exp, T0 + 600);
        assert_eq!(v.claims.boards, None, "every board, by default");
        let on = mint_for_attempt(&key, &Attempt::new(st.clone(), ProfileName::new("fx").unwrap(), "att_9", T0 + 60).board(BoardName::new("wb-3").unwrap()), T0).unwrap();
        let on = r.verify_at(&on.token, T0).unwrap();
        assert!(on.allows_board("wb-3") && !on.allows_board("main"), "an attempt on one board");
        assert_eq!(v.caps.to_string(), "team/alpha/=read,post,label,claim", "everything the key allows, by default");
        assert!(r.verify_at(&m.token, T0 + 600 + 60).is_err());
        assert!(mint_for_attempt(&key, &Attempt::new(st.clone(), ProfileName::new("x").unwrap(), "att_2", T0), T0).is_err(), "an attempt that has ended");
        assert!(matches!(
            mint_for_attempt(&key, &Attempt::new(st, ProfileName::new("x").unwrap(), "att_3", T0 + 7200), T0),
            Err(TokenError::LifetimeTooLong { .. })
        ));
    }

    #[test]
    fn a_hosts_key_mints_only_for_the_host_and_its_channels() {
        let (key, r, st) = setup();
        let ada = Principal::person("ada").unwrap();
        let a = Attempt::new(ada.clone(), ProfileName::new("fx").unwrap(), "att_1", T0 + 60);
        assert_eq!(mint_for_attempt(&key, &a, T0).unwrap_err(), TokenError::PrincipalNotAllowed(ada), "the host cannot act as a person");
        let a = Attempt::new(st.clone(), ProfileName::new("fx").unwrap(), "att_1", T0 + 60).caps(Capabilities::parse("team/beta/=all").unwrap());
        assert_eq!(mint_for_attempt(&key, &a, T0).unwrap_err(), TokenError::NoCapabilities);
        let a = Attempt::new(st, ProfileName::new("fx").unwrap(), "att_1", T0 + 60).caps(Capabilities::parse("team/=all").unwrap());
        let v = r.verify_at(&mint_for_attempt(&key, &a, T0).unwrap().token, T0).unwrap();
        assert_eq!(v.caps.to_string(), "team/alpha/=read,post,label,claim", "asked for all of team/, got the key's part");
    }

    #[test]
    fn the_boards_grants_still_apply_to_a_hosts_agents() {
        let (key, r, st) = setup();
        let m = mint_for_attempt(&key, &Attempt::new(st.clone(), ProfileName::new("fixer-3").unwrap(), "att_1", T0 + 600), T0).unwrap();
        let v = r.verify_at(&m.token, T0).unwrap();
        let mut g = Grants::local();
        g.set(Grant::new(Subject::Principal(st.clone()), "team/alpha/".parse().unwrap(), Verbs::ALL));
        // A profile that has grants has no verb where none of them matches: give it team/alpha/, narrowed on plans.
        g.set(Grant::new(Subject::Profile(st.clone(), ProfileName::new("fixer-3").unwrap()), "team/alpha/".parse().unwrap(), Verbs::ALL));
        g.set(Grant::new(Subject::Profile(st, ProfileName::new("fixer-3").unwrap()), "team/alpha/plans".parse().unwrap(), Verbs::from(Verb::Read)));
        assert!(g.check(&v, &ch("team/alpha/tasks"), Verb::Claim).allowed);
        let d = g.check(&v, &ch("team/alpha/plans"), Verb::Post);
        assert!(!d.allowed);
        assert_eq!(d.decided_by.layer, Layer::Profile);
        assert!(!g.check(&v, &ch("team/alpha/tasks"), Verb::Manage).allowed, "the grant allows manage; the key does not");
    }
}
