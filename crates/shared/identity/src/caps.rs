//! Capability maps: channel pattern → verbs. A map allows a verb on a channel when some pattern that matches the
//! channel lists the verb (the union of its entries). A key has one, as its ceiling; a token has one, intersected
//! with its key's.

use crate::channel::{Channel, Pattern};
use crate::verbs::{Verb, Verbs};
use std::collections::BTreeMap;
use std::fmt;

/// Channel pattern → verbs.
#[derive(Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Capabilities(BTreeMap<Pattern, Verbs>);

impl Capabilities {
    /// Nothing at all.
    pub fn none() -> Capabilities {
        Capabilities(BTreeMap::new())
    }

    /// Every verb on every channel (`* → all`).
    pub fn all() -> Capabilities {
        Capabilities::none().with(Pattern::Any, Verbs::ALL)
    }

    /// Add verbs on a pattern (to those it has).
    pub fn with(mut self, pattern: Pattern, verbs: Verbs) -> Capabilities {
        self.add(pattern, verbs);
        self
    }

    pub fn add(&mut self, pattern: Pattern, verbs: Verbs) {
        if verbs.is_empty() {
            return;
        }
        let e = self.0.entry(pattern).or_default();
        *e = e.or(verbs);
    }

    /// Parse `pattern=verbs` pairs separated by `;` (`dev/=read,post;*=read`), the form a CLI takes.
    pub fn parse(s: &str) -> Result<Capabilities, String> {
        let mut c = Capabilities::none();
        for part in s.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (p, v) = part.split_once('=').ok_or_else(|| format!("{part:?}: a capability is <pattern>=<verbs>"))?;
            c.add(Pattern::parse(p.trim()).map_err(|e| e.to_string())?, Verbs::parse(v)?);
        }
        Ok(c)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&Pattern, Verbs)> {
        self.0.iter().map(|(p, v)| (p, *v))
    }

    /// The verbs allowed on a channel.
    pub fn verbs_on(&self, c: &Channel) -> Verbs {
        self.0.iter().filter(|(p, _)| p.matches(c)).fold(Verbs::NONE, |a, (_, v)| a.or(*v))
    }

    pub fn allows(&self, c: &Channel, v: Verb) -> bool {
        self.verbs_on(c).has(v)
    }

    /// The most specific entry that allows a verb on a channel: what an explanation names.
    pub fn allowing(&self, c: &Channel, v: Verb) -> Option<(&Pattern, Verbs)> {
        self.0.iter().filter(|(p, vs)| p.matches(c) && vs.has(v)).max_by_key(|(p, _)| p.specificity()).map(|(p, v)| (p, *v))
    }

    /// What both allow, and nothing else: for every channel and verb, `a.intersect(b).allows(c, v)` is
    /// `a.allows(c, v) && b.allows(c, v)`. (Two patterns that both match a channel nest, so each pair of entries
    /// meets in the narrower pattern with the verbs both list.)
    pub fn intersect(&self, other: &Capabilities) -> Capabilities {
        let mut out = Capabilities::none();
        for (p, a) in &self.0 {
            for (q, b) in &other.0 {
                if let Some(r) = p.intersect(q) {
                    out.add(r, a.and(*b));
                }
            }
        }
        out.simplified()
    }

    /// The same map with each entry's verbs less those a broader entry already gives (and empty entries dropped).
    /// Every broader entry's verbs are still given by it or by one broader again, so nothing allowed changes.
    fn simplified(self) -> Capabilities {
        let mut out = Capabilities::none();
        for (p, v) in &self.0 {
            let broader = self.0.iter().filter(|(q, _)| *q != p && q.contains(p)).fold(Verbs::NONE, |a, (_, w)| a.or(*w));
            out.add(p.clone(), v.minus(broader));
        }
        out
    }

    /// Whether this allows nothing `other` does not: every entry's verbs, on its pattern, are allowed by `other`.
    /// (An entry on a pattern is covered when `other`'s entries on patterns containing it list its verbs.)
    pub fn is_within(&self, other: &Capabilities) -> bool {
        self.0.iter().all(|(p, v)| {
            let covering = other.0.iter().filter(|(q, _)| q.contains(p)).fold(Verbs::NONE, |a, (_, w)| a.or(*w));
            v.is_subset_of(covering)
        })
    }
}

impl fmt::Display for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.0.iter().map(|(p, v)| format!("{p}={v}")).collect();
        f.write_str(&parts.join(";"))
    }
}

impl fmt::Debug for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Capabilities({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(s: &str) -> Capabilities {
        Capabilities::parse(s).unwrap()
    }
    fn ch(s: &str) -> Channel {
        Channel::new(s).unwrap()
    }

    const CHANNELS: [&str; 8] = ["dev", "dev/a", "dev/a/x", "dev/b", "ops", "ops/deploy", "direct/ada+bob", "x"];

    #[test]
    fn a_map_allows_the_union_of_its_matching_entries() {
        let c = caps("dev/=read,post; *=read; dev/a=claim");
        assert!(c.allows(&ch("ops"), Verb::Read));
        assert!(!c.allows(&ch("ops"), Verb::Post));
        assert!(c.allows(&ch("dev/b"), Verb::Post));
        assert_eq!(c.verbs_on(&ch("dev/a")).to_string(), "read,post,claim");
        assert!(!c.allows(&ch("dev/a/x"), Verb::Claim), "an exact pattern is that channel only");
        assert_eq!(c.allowing(&ch("dev/a"), Verb::Read).map(|(p, _)| p.to_string()).as_deref(), Some("dev/"));
        assert_eq!(c.allowing(&ch("ops"), Verb::Read).map(|(p, _)| p.to_string()).as_deref(), Some("*"));
        assert_eq!(c.allowing(&ch("ops"), Verb::Manage), None);
        assert!(Capabilities::none().verbs_on(&ch("dev")).is_empty());
        assert!(Capabilities::all().allows(&ch("dev"), Verb::Manage));
        assert!(Capabilities::parse("dev").is_err());
        assert!(Capabilities::parse("dev/=fly").is_err());
        let j = serde_json::to_string(&c).unwrap();
        assert_eq!(serde_json::from_str::<Capabilities>(&j).unwrap(), c);
        assert_eq!(c.to_string(), "*=read;dev/=read,post;dev/a=claim");
    }

    #[test]
    fn intersection_allows_exactly_what_both_allow() {
        let maps = [
            "*=all",
            "",
            "dev/=read,post;*=read",
            "dev/a/=all;ops=read",
            "dev=post,label;dev/b=claim",
            "direct/=read,post;dev/a=read",
            "*=read,claim;ops/=manage",
        ]
        .map(caps);
        for a in &maps {
            for b in &maps {
                let i = a.intersect(b);
                for c in CHANNELS.map(ch) {
                    for v in Verb::ALL {
                        assert_eq!(i.allows(&c, v), a.allows(&c, v) && b.allows(&c, v), "({a}) ∩ ({b}) = ({i}) on {c} {v}");
                    }
                }
                assert!(i.is_within(a) && i.is_within(b), "({a}) ∩ ({b}) = ({i})");
                assert_eq!(i, b.intersect(a));
            }
        }
        assert_eq!(caps("dev/=read,post;*=read").intersect(&Capabilities::all()).to_string(), "*=read;dev/=post", "simplified: dev/'s read is in *'s");
    }

    #[test]
    fn within_means_never_more() {
        assert!(caps("dev/=read").is_within(&caps("*=read")));
        assert!(caps("dev/a=read,post").is_within(&caps("dev/=read;dev/a/=post")));
        assert!(!caps("dev/=read").is_within(&caps("dev/a/=read")));
        assert!(!caps("*=read").is_within(&caps("dev/=all")));
        assert!(!caps("dev/=claim").is_within(&caps("*=read")));
        assert!(Capabilities::none().is_within(&Capabilities::none()));
    }
}
