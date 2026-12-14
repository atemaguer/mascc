//! Grants and the capability check.
//!
//! A grant is subject × channel pattern × verbs: on the channels the pattern matches, the subject may do those verbs
//! and no others. The subject is everyone, a principal, or a principal under one profile.
//!
//! **Which grant decides** a principal's access to a channel: of the grants to everyone or to that principal whose
//! pattern matches the channel, the one with the most specific pattern; between two of equal pattern, the one to
//! the principal (the closer subject). Its verbs are the answer. So a private channel is two grants: everyone gets
//! no verbs on it, its members get theirs ([`Grants::private_channel`]).
//!
//! **A profile only narrows.** An actor under a profile has its principal's access, intersected with what the most
//! specific grant to that profile allows. A profile with no grants at all is not narrowed; a profile that has grants,
//! but none whose pattern matches the channel, has no verb there. A grant to a profile can take verbs away, never add
//! them.
//!
//! **A token only narrows.** A check made with a verified token also needs the token's capabilities (already
//! intersected with its key's) to allow the verb, and the token's tenant to be the grants'.
//!
//! **Defaults.** With no grants set, a local board allows everything ([`Fallback::AllowWhileEmpty`], what
//! [`Grants::local`] makes). Once any grant is set, a channel no grant covers is denied; grant `everyone * all` to
//! keep the rest open. A hosted project uses [`Fallback::Deny`].
//!
//! [`Grants::check`] answers allow or deny with the deciding basis; [`Grants::explain`] adds every step and every
//! grant that matched.

use crate::channel::{Channel, Pattern};
use crate::principal::{Actor, Principal, ProfileName};
use crate::tenant::Project;
use crate::token::{KeyId, Verified};
use crate::verbs::{Verb, Verbs};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Whom a grant is to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Subject {
    Everyone,
    Principal(Principal),
    /// A principal under one profile: such a grant narrows, never widens.
    Profile(Principal, ProfileName),
}

impl Subject {
    /// How close to an actor: 0 for everyone, 1 for the principal. (A profile's grants are weighed apart.)
    fn closeness(&self) -> u8 {
        match self {
            Subject::Everyone => 0,
            Subject::Principal(_) => 1,
            Subject::Profile(..) => 2,
        }
    }

    /// Parse `*` (everyone), `person:ada`, or `fx via person:ada`.
    pub fn parse(s: &str) -> Result<Subject, String> {
        let s = s.trim();
        if s == "*" {
            return Ok(Subject::Everyone);
        }
        if let Some((prof, p)) = s.split_once(" via ") {
            return Ok(Subject::Profile(Principal::parse(p.trim()).map_err(|e| e.to_string())?, ProfileName::new(prof.trim()).map_err(|e| e.to_string())?));
        }
        Principal::parse(s).map(Subject::Principal).map_err(|e| e.to_string())
    }
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Subject::Everyone => f.write_str("*"),
            Subject::Principal(p) => write!(f, "{p}"),
            Subject::Profile(p, n) => write!(f, "{n} via {p}"),
        }
    }
}

impl Serialize for Subject {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Subject {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Subject::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

/// On the channels `pattern` matches, `subject` may do `verbs`, and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub subject: Subject,
    pub pattern: Pattern,
    pub verbs: Verbs,
}

impl Grant {
    pub fn new(subject: Subject, pattern: Pattern, verbs: Verbs) -> Grant {
        Grant { subject, pattern, verbs }
    }
}

impl fmt::Display for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = if self.verbs.is_empty() { "none".to_string() } else { self.verbs.to_string() };
        write!(f, "{} on {}: {v}", self.subject, self.pattern)
    }
}

/// What applies where no grant matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    /// Allow everything while no grant is set; deny what no grant covers once one is (local use).
    AllowWhileEmpty,
    /// Deny what no grant covers (a hosted project).
    Deny,
}

/// Who is checked: a verified token, or an actor the caller has already identified (the local socket, a test).
#[derive(Debug, Clone, Copy)]
pub enum Who<'a> {
    Token(&'a Verified),
    Actor(&'a Actor),
}

impl<'a> From<&'a Verified> for Who<'a> {
    fn from(v: &'a Verified) -> Who<'a> {
        Who::Token(v)
    }
}

impl<'a> From<&'a Actor> for Who<'a> {
    fn from(a: &'a Actor) -> Who<'a> {
        Who::Actor(a)
    }
}

/// What a step of a check rested on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Basis {
    /// A grant: the one that decided.
    Grant(Grant),
    /// No grant is set and the fallback allows everything.
    NoGrantsSet,
    /// No grant covers this channel for this actor.
    NoMatchingGrant,
    /// The profile has no grants at all: its principal's access stands.
    NoProfileGrant,
    /// The profile has grants, but none covers this channel: it has no verb here.
    NoMatchingProfileGrant,
    /// The token's capabilities allow it, by this entry.
    TokenCapability(Pattern, Verbs),
    /// The token's capabilities do not allow it.
    TokenLacks,
    /// The key's capabilities allow it, by this entry.
    KeyCapability(KeyId, Pattern, Verbs),
    /// The token's key does not allow it.
    KeyLacks(KeyId),
    /// The token is another tenant's.
    WrongTenant(Project),
}

impl fmt::Display for Basis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Basis::Grant(g) => write!(f, "the grant {g}"),
            Basis::NoGrantsSet => f.write_str("no grant is set (a local board allows everything until one is)"),
            Basis::NoMatchingGrant => f.write_str("no grant covers this channel"),
            Basis::NoProfileGrant => f.write_str("the profile has no grants (its principal's access stands)"),
            Basis::NoMatchingProfileGrant => f.write_str("the profile has grants, but none covers this channel"),
            Basis::TokenCapability(p, v) => write!(f, "the token's capability {p}={v}"),
            Basis::TokenLacks => f.write_str("the token's capabilities do not include it"),
            Basis::KeyCapability(k, p, v) => write!(f, "the key {k}'s capability {p}={v}"),
            Basis::KeyLacks(k) => write!(f, "the key {k} does not allow it"),
            Basis::WrongTenant(t) => write!(f, "the token is the tenant {t}'s"),
        }
    }
}

/// Which part of a check a step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Tenant,
    Token,
    Key,
    Grants,
    Profile,
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Layer::Tenant => "tenant",
            Layer::Token => "token",
            Layer::Key => "key",
            Layer::Grants => "grants",
            Layer::Profile => "profile",
        })
    }
}

/// One step of a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub layer: Layer,
    pub allowed: bool,
    pub basis: Basis,
}

/// The answer of a check: allowed or not, and the step that decided (the first that denied, else the grants').
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    pub decided_by: Step,
}

impl Decision {
    /// The deciding grant, if a grant decided.
    pub fn grant(&self) -> Option<&Grant> {
        match &self.decided_by.basis {
            Basis::Grant(g) => Some(g),
            _ => None,
        }
    }
}

/// A check with its reasons: every step in order, and every grant that matched the channel for the actor, the
/// deciding one first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    pub actor: Actor,
    pub channel: Channel,
    pub verb: Verb,
    pub decision: Decision,
    pub steps: Vec<Step>,
    pub matched: Vec<Grant>,
}

impl fmt::Display for Explanation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let verdict = if self.decision.allowed { "allowed" } else { "denied" };
        writeln!(f, "{} may{} {} on {}: {verdict} by {}", self.actor, if self.decision.allowed { "" } else { " not" }, self.verb, self.channel, self.decision.decided_by.basis)?;
        for s in &self.steps {
            writeln!(f, "  {:<7} {:<5} {}", s.layer.to_string(), if s.allowed { "allow" } else { "deny" }, s.basis)?;
        }
        if !self.matched.is_empty() {
            writeln!(f, "  grants that match, by precedence:")?;
            for g in &self.matched {
                writeln!(f, "    {g}")?;
            }
        }
        Ok(())
    }
}

/// A tenant's grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grants {
    pub tenant: Project,
    pub fallback: Fallback,
    grants: Vec<Grant>,
}

impl Grants {
    pub fn new(tenant: Project, fallback: Fallback) -> Grants {
        Grants { tenant, fallback, grants: Vec::new() }
    }

    /// The local default: the implicit tenant, everything allowed until a grant is set.
    pub fn local() -> Grants {
        Grants::new(Project::local(), Fallback::AllowWhileEmpty)
    }

    pub fn all(&self) -> &[Grant] {
        &self.grants
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    /// Set a grant, replacing the one of the same subject and pattern.
    pub fn set(&mut self, g: Grant) {
        match self.grants.iter_mut().find(|x| x.subject == g.subject && x.pattern == g.pattern) {
            Some(x) => x.verbs = g.verbs,
            None => self.grants.push(g),
        }
    }

    pub fn with(mut self, g: Grant) -> Grants {
        self.set(g);
        self
    }

    /// Remove the grant of a subject and pattern.
    pub fn remove(&mut self, subject: &Subject, pattern: &Pattern) -> Option<Grant> {
        let i = self.grants.iter().position(|x| x.subject == *subject && x.pattern == *pattern)?;
        Some(self.grants.remove(i))
    }

    /// Make a channel private to its members: everyone gets no verbs on it, each member gets `verbs`.
    pub fn private_channel(&mut self, channel: &Channel, members: &[Principal], verbs: Verbs) {
        self.set(Grant::new(Subject::Everyone, Pattern::exact(channel), Verbs::NONE));
        for m in members {
            self.set(Grant::new(Subject::Principal(m.clone()), Pattern::exact(channel), verbs));
        }
    }

    /// Whether `who` may do `verb` on `channel`, and what decided.
    pub fn check<'a>(&self, who: impl Into<Who<'a>>, channel: &Channel, verb: Verb) -> Decision {
        self.explain(who, channel, verb).decision
    }

    /// [`Grants::check`] with every step and every matching grant.
    pub fn explain<'a>(&self, who: impl Into<Who<'a>>, channel: &Channel, verb: Verb) -> Explanation {
        let who = who.into();
        let actor = match who {
            Who::Token(v) => v.actor(),
            Who::Actor(a) => a.clone(),
        };
        let mut steps = Vec::new();
        if let Who::Token(v) = who {
            if *v.tenant() != self.tenant {
                steps.push(Step { layer: Layer::Tenant, allowed: false, basis: Basis::WrongTenant(v.tenant().clone()) });
            }
            steps.push(match v.claims.caps.allowing(channel, verb) {
                Some((p, vs)) => Step { layer: Layer::Token, allowed: true, basis: Basis::TokenCapability(p.clone(), vs) },
                None => Step { layer: Layer::Token, allowed: false, basis: Basis::TokenLacks },
            });
            steps.push(match v.key_caps.allowing(channel, verb) {
                Some((p, vs)) => Step { layer: Layer::Key, allowed: true, basis: Basis::KeyCapability(v.key.clone(), p.clone(), vs) },
                None => Step { layer: Layer::Key, allowed: false, basis: Basis::KeyLacks(v.key.clone()) },
            });
            debug_assert_eq!(v.caps.allows(channel, verb), steps.iter().filter(|s| matches!(s.layer, Layer::Token | Layer::Key)).all(|s| s.allowed));
        }

        let principal_rank = |g: &Grant| (g.pattern.specificity(), g.subject.closeness());
        let mut matched: Vec<&Grant> = self
            .grants
            .iter()
            .filter(|g| g.pattern.matches(channel))
            .filter(|g| match &g.subject {
                Subject::Everyone => true,
                Subject::Principal(p) => *p == actor.principal,
                Subject::Profile(p, n) => *p == actor.principal && actor.profile.as_ref() == Some(n),
            })
            .collect();
        let (mut profile, mut principal): (Vec<&Grant>, Vec<&Grant>) = matched.iter().partition(|g| matches!(g.subject, Subject::Profile(..)));
        principal.sort_by_key(|g| std::cmp::Reverse(principal_rank(g)));
        profile.sort_by_key(|g| std::cmp::Reverse(g.pattern.specificity()));

        steps.push(match principal.first() {
            Some(g) => Step { layer: Layer::Grants, allowed: g.verbs.has(verb), basis: Basis::Grant((*g).clone()) },
            None if self.grants.is_empty() && self.fallback == Fallback::AllowWhileEmpty => Step { layer: Layer::Grants, allowed: true, basis: Basis::NoGrantsSet },
            None => Step { layer: Layer::Grants, allowed: false, basis: Basis::NoMatchingGrant },
        });
        if actor.profile.is_some() {
            steps.push(match profile.first() {
                Some(g) => Step { layer: Layer::Profile, allowed: g.verbs.has(verb), basis: Basis::Grant((*g).clone()) },
                None if self.has_profile_grants(&actor) => Step { layer: Layer::Profile, allowed: false, basis: Basis::NoMatchingProfileGrant },
                None => Step { layer: Layer::Profile, allowed: true, basis: Basis::NoProfileGrant },
            });
        }

        let allowed = steps.iter().all(|s| s.allowed);
        let decided_by = steps.iter().find(|s| !s.allowed).or_else(|| steps.iter().find(|s| s.layer == Layer::Grants)).cloned().expect("a grants step");
        principal.extend(profile);
        matched = principal;
        Explanation { actor, channel: channel.clone(), verb, decision: Decision { allowed, decided_by }, steps, matched: matched.into_iter().cloned().collect() }
    }

    /// Whether any grant is to `actor`'s profile (on any pattern).
    fn has_profile_grants(&self, actor: &Actor) -> bool {
        self.grants.iter().any(|g| matches!(&g.subject, Subject::Profile(p, n) if *p == actor.principal && actor.profile.as_ref() == Some(n)))
    }

    /// The capabilities `who` has here, over a set of channels: a convenience for a client that wants to show what
    /// it may do (not a substitute for [`Grants::check`] on each call).
    pub fn verbs_on<'a>(&self, who: impl Into<Who<'a>> + Copy, channel: &Channel) -> Verbs {
        Verb::ALL.into_iter().filter(|v| self.check(who, channel, *v).allowed).fold(Verbs::NONE, |a, v| a.or(v.into()))
    }
}

/// A token's own map, for a caller that has no grants (a host that checks only what it minted).
pub fn token_allows(v: &Verified, channel: &Channel, verb: Verb) -> bool {
    v.caps.allows(channel, verb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Capabilities;
    use crate::tenant::{OrgId, ProjectId};
    use crate::token::{KeyScope, Keyring, SigningKey, TokenRequest};

    const T0: u64 = 1_800_000_000;

    fn ch(s: &str) -> Channel {
        Channel::new(s).unwrap()
    }
    fn pat(s: &str) -> Pattern {
        Pattern::parse(s).unwrap()
    }
    fn v(s: &str) -> Verbs {
        Verbs::parse(s).unwrap()
    }
    fn person(n: &str) -> Principal {
        Principal::person(n).unwrap()
    }
    fn grant(subject: &str, pattern: &str, verbs: &str) -> Grant {
        Grant::new(Subject::parse(subject).unwrap(), pat(pattern), v(verbs))
    }
    fn actor(s: &str) -> Actor {
        match s.split_once(" via ") {
            Some((prof, p)) => Actor::via(person(p), ProfileName::new(prof).unwrap()),
            None => Actor::of(person(s)),
        }
    }

    #[test]
    fn locally_everything_is_allowed_until_a_grant_is_set() {
        let g = Grants::local();
        let d = g.check(&actor("ada"), &ch("dev"), Verb::Manage);
        assert!(d.allowed);
        assert_eq!(d.decided_by.basis, Basis::NoGrantsSet);
        let g = g.with(grant("person:bob", "ops/", "read"));
        let d = g.check(&actor("ada"), &ch("dev"), Verb::Read);
        assert!(!d.allowed, "once a grant is set, what none covers is denied");
        assert_eq!(d.decided_by.basis, Basis::NoMatchingGrant);
        let hosted = Grants::new(Project::local(), Fallback::Deny);
        assert!(!hosted.check(&actor("ada"), &ch("dev"), Verb::Read).allowed);
    }

    #[test]
    fn the_most_specific_pattern_wins() {
        let g = Grants::local().with(grant("*", "*", "read,post")).with(grant("*", "dev/", "read")).with(grant("*", "dev/reviews", "read,post,label"));
        let d = g.check(&actor("ada"), &ch("ops"), Verb::Post);
        assert!(d.allowed);
        assert_eq!(d.grant(), Some(&grant("*", "*", "read,post")));
        let d = g.check(&actor("ada"), &ch("dev/x"), Verb::Post);
        assert!(!d.allowed, "dev/ is more specific than * and has no post");
        assert_eq!(d.grant(), Some(&grant("*", "dev/", "read")));
        assert!(g.check(&actor("ada"), &ch("dev/reviews"), Verb::Label).allowed);
        assert!(!g.check(&actor("ada"), &ch("dev/reviews/x"), Verb::Label).allowed, "an exact pattern is that channel only");
        // A more specific pattern beats a closer principal.
        let g = g.with(grant("person:ada", "*", "all"));
        let d = g.check(&actor("ada"), &ch("dev/x"), Verb::Post);
        assert!(!d.allowed);
        assert_eq!(d.grant(), Some(&grant("*", "dev/", "read")));
        assert!(g.check(&actor("ada"), &ch("ops"), Verb::Manage).allowed, "ada's * beats everyone's *");
    }

    #[test]
    fn then_the_closest_principal() {
        let g = Grants::local().with(grant("*", "dev/", "read")).with(grant("person:ada", "dev/", "read,post,claim"));
        let d = g.check(&actor("ada"), &ch("dev"), Verb::Claim);
        assert!(d.allowed);
        assert_eq!(d.grant(), Some(&grant("person:ada", "dev/", "read,post,claim")));
        let d = g.check(&actor("bob"), &ch("dev"), Verb::Claim);
        assert!(!d.allowed);
        assert_eq!(d.grant(), Some(&grant("*", "dev/", "read")));
        // A closer grant can also take away.
        let g = g.with(grant("person:eve", "dev/", ""));
        assert!(!g.check(&actor("eve"), &ch("dev"), Verb::Read).allowed);
        assert!(g.check(&actor("bob"), &ch("dev"), Verb::Read).allowed);
        // A service principal of the same name is another principal.
        let svc = Actor::of(Principal::service("ada").unwrap());
        assert_eq!(g.check(&svc, &ch("dev"), Verb::Claim).grant(), Some(&grant("*", "dev/", "read")));
    }

    #[test]
    fn a_private_channel_is_allow_me_and_everyone_none() {
        let mut g = Grants::local().with(grant("*", "*", "all"));
        let dm = ch("direct/ada+bob");
        g.private_channel(&dm, &[person("ada"), person("bob")], v("read,post,label"));
        assert_eq!(g.all().len(), 4);
        assert!(g.check(&actor("ada"), &dm, Verb::Post).allowed);
        assert!(g.check(&actor("bob"), &dm, Verb::Read).allowed);
        let d = g.check(&actor("eve"), &dm, Verb::Read);
        assert!(!d.allowed);
        assert_eq!(d.grant(), Some(&grant("*", "direct/ada+bob", "")));
        assert!(!g.check(&actor("ada"), &dm, Verb::Manage).allowed);
        assert!(g.check(&actor("eve"), &ch("dev"), Verb::Post).allowed, "the rest stays open");
        // The members' broader grants do not reach into it, and set replaces.
        g.set(grant("person:ada", "direct/ada+bob", "read"));
        assert!(!g.check(&actor("ada"), &dm, Verb::Post).allowed);
        assert!(g.remove(&Subject::parse("person:ada").unwrap(), &pat("direct/ada+bob")).is_some());
        assert!(!g.check(&actor("ada"), &dm, Verb::Read).allowed, "without her grant, everyone's none applies");
    }

    #[test]
    fn a_profile_only_narrows() {
        let g = Grants::local()
            .with(grant("*", "*", "read"))
            .with(grant("person:ada", "dev/", "read,post,claim"))
            // An attempt to widen: fx via ada on ops and on dev/ with manage.
            .with(grant("fx via person:ada", "ops/", "read,post,manage"))
            .with(grant("fx via person:ada", "dev/", "read,post,manage"))
            // A narrowing: fx may not claim in dev/reviews.
            .with(grant("fx via person:ada", "dev/reviews", "read,post"));
        let fx = actor("fx via ada");
        assert!(g.check(&fx, &ch("dev/x"), Verb::Post).allowed, "the principal's access stands under the profile");
        assert!(!g.check(&fx, &ch("dev/x"), Verb::Claim).allowed, "the profile grant on dev/ lists no claim");
        let d = g.check(&fx, &ch("dev/x"), Verb::Manage);
        assert!(!d.allowed, "a profile grant cannot add manage");
        assert_eq!(d.decided_by.layer, Layer::Grants);
        assert_eq!(d.grant(), Some(&grant("person:ada", "dev/", "read,post,claim")));
        assert!(!g.check(&fx, &ch("ops"), Verb::Post).allowed, "nor post on ops");
        let d = g.check(&fx, &ch("dev/reviews"), Verb::Claim);
        assert!(!d.allowed);
        assert_eq!(d.decided_by.layer, Layer::Profile);
        assert_eq!(d.grant(), Some(&grant("fx via person:ada", "dev/reviews", "read,post")));
        assert!(g.check(&actor("ada"), &ch("dev/reviews"), Verb::Claim).allowed, "ada herself still may");
        let other = actor("other via ada");
        assert!(g.check(&other, &ch("dev/reviews"), Verb::Claim).allowed, "another profile has ada's access");
        assert_eq!(g.explain(&other, &ch("dev/reviews"), Verb::Claim).steps.last().unwrap().basis, Basis::NoProfileGrant);
        // fx has grants, none on qa: no verb there, though ada may read it.
        assert!(g.check(&actor("ada"), &ch("qa"), Verb::Read).allowed);
        let d = g.check(&fx, &ch("qa"), Verb::Read);
        assert!(!d.allowed);
        assert_eq!((d.decided_by.layer, d.decided_by.basis), (Layer::Profile, Basis::NoMatchingProfileGrant));
        // Whatever the grants, a profile's verbs are within its principal's.
        for c in ["dev", "dev/x", "dev/reviews", "ops", "ops/a", "x"].map(ch) {
            assert!(g.verbs_on(&fx, &c).is_subset_of(g.verbs_on(&actor("ada"), &c)), "{c}");
        }
        // A profile grant alone (no grant to the principal) gives nothing on a closed board.
        let only = Grants::new(Project::local(), Fallback::Deny).with(grant("fx via person:ada", "*", "all"));
        assert!(!only.check(&fx, &ch("dev"), Verb::Read).allowed);
    }

    fn token(caps: &str, key_caps: &str, profile: Option<&str>) -> (Verified, SigningKey) {
        let k = SigningKey::from_seed(KeyId::new("k1").unwrap(), Project::local(), KeyScope::new(Capabilities::parse(key_caps).unwrap()), [3; 32]).unwrap();
        let mut req = TokenRequest::new(person("ada"), Capabilities::parse(caps).unwrap(), 600);
        if let Some(p) = profile {
            req = req.profile(ProfileName::new(p).unwrap());
        }
        let m = k.mint(&req, T0).unwrap();
        let mut r = Keyring::new();
        r.add(k.record());
        (r.verify_at(&m.token, T0).unwrap(), k)
    }

    #[test]
    fn a_token_only_narrows_the_grants() {
        let g = Grants::local().with(grant("person:ada", "*", "all"));
        let (t, _) = token("dev/=read,post", "*=all", None);
        assert!(g.check(&t, &ch("dev/x"), Verb::Post).allowed);
        let d = g.check(&t, &ch("dev/x"), Verb::Claim);
        assert!(!d.allowed, "the grant allows claim; the token does not");
        assert_eq!(d.decided_by, Step { layer: Layer::Token, allowed: false, basis: Basis::TokenLacks });
        assert!(!g.check(&t, &ch("ops"), Verb::Read).allowed);
        // A token cannot widen the grants either.
        let g = Grants::local().with(grant("*", "*", "read"));
        let (t, _) = token("*=all", "*=all", None);
        let d = g.check(&t, &ch("dev"), Verb::Post);
        assert!(!d.allowed);
        assert_eq!(d.grant(), Some(&grant("*", "*", "read")));
        // On a board with no grants, the token is the limit.
        let (t, _) = token("dev/=read", "*=all", None);
        assert!(Grants::local().check(&t, &ch("dev"), Verb::Read).allowed);
        assert!(!Grants::local().check(&t, &ch("dev"), Verb::Post).allowed);
        assert!(token_allows(&t, &ch("dev"), Verb::Read));
        // The token's profile is the actor's.
        let g = Grants::local().with(grant("person:ada", "*", "all")).with(grant("fx via person:ada", "*", "read"));
        let (t, _) = token("*=all", "*=all", Some("fx"));
        let d = g.check(&t, &ch("dev"), Verb::Post);
        assert!(!d.allowed);
        assert_eq!(d.decided_by.layer, Layer::Profile);
    }

    #[test]
    fn a_token_of_another_tenant_is_denied() {
        let acme = Project::new(OrgId::new("acme").unwrap(), ProjectId::new("web").unwrap());
        let g = Grants::new(acme.clone(), Fallback::AllowWhileEmpty);
        let (t, _) = token("*=all", "*=all", None);
        let d = g.check(&t, &ch("dev"), Verb::Read);
        assert!(!d.allowed);
        assert_eq!(d.decided_by.basis, Basis::WrongTenant(Project::local()));
        assert!(Grants::local().check(&t, &ch("dev"), Verb::Read).allowed);
    }

    #[test]
    fn explain_names_what_decided_and_what_matched() {
        let g = Grants::local()
            .with(grant("*", "*", "read"))
            .with(grant("*", "dev/", "read,post"))
            .with(grant("person:ada", "dev/", "all"))
            .with(grant("person:bob", "dev/", "read"))
            .with(grant("fx via person:ada", "dev/", "read,post"));
        let (t, _) = token("dev/=read,post,claim", "*=all", Some("fx"));
        let e = g.explain(&t, &ch("dev/a"), Verb::Claim);
        assert!(!e.decision.allowed);
        assert_eq!(e.decision.grant(), Some(&grant("fx via person:ada", "dev/", "read,post")));
        assert_eq!(e.steps.iter().map(|s| (s.layer, s.allowed)).collect::<Vec<_>>(), vec![(Layer::Token, true), (Layer::Key, true), (Layer::Grants, true), (Layer::Profile, false)]);
        assert_eq!(e.steps[0].basis, Basis::TokenCapability(pat("dev/"), v("read,post,claim")));
        assert_eq!(e.steps[2].basis, Basis::Grant(grant("person:ada", "dev/", "all")));
        assert_eq!(
            e.matched,
            vec![grant("person:ada", "dev/", "all"), grant("*", "dev/", "read,post"), grant("*", "*", "read"), grant("fx via person:ada", "dev/", "read,post")],
            "by precedence: pattern, then subject; bob's grant is not his; the profile's apart"
        );
        let text = e.to_string();
        assert!(text.starts_with("fx via ada may not claim on dev/a: denied by the grant fx via person:ada on dev/: read,post"), "{text}");
        assert!(text.contains("grants  allow the grant person:ada on dev/: all"), "{text}");

        let e = g.explain(&t, &ch("dev/a"), Verb::Post);
        assert!(e.decision.allowed);
        assert_eq!(e.decision.grant(), Some(&grant("person:ada", "dev/", "all")), "when all allow, the principal's grant decided");
        assert_eq!(g.check(&t, &ch("dev/a"), Verb::Post), e.decision);
        let e = g.explain(&actor("eve"), &ch("ops"), Verb::Post);
        assert_eq!(e.steps.len(), 1, "an actor without a token or profile: the grants only");
        assert!(e.to_string().contains("grant * on *: read"), "{e}");
    }

    #[test]
    fn grants_round_trip_as_json() {
        let g = Grants::local().with(grant("*", "*", "read")).with(grant("fx via person:ada", "dev/", "")).with(grant("service:ci", "ci/", "post,sync"));
        let j = serde_json::to_string(&g).unwrap();
        assert!(j.contains(r#"{"subject":"fx via person:ada","pattern":"dev/","verbs":""}"#), "{j}");
        assert_eq!(serde_json::from_str::<Grants>(&j).unwrap(), g);
        assert!(Subject::parse("ada").is_err());
        assert!(Subject::parse("f x via person:ada").is_err());
    }
}
