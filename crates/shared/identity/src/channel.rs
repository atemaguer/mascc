//! Channels and channel patterns.
//!
//! A channel is a path of segments: `dev`, `dev/reviews`, `direct/ada+bob`. A pattern names a set of channels:
//!
//! | Pattern | Matches |
//! | --- | --- |
//! | `dev/reviews` | that channel only |
//! | `dev/` | `dev` and every channel under it (`dev/reviews`, `dev/a/b`) |
//! | `*` | every channel |
//!
//! Patterns nest like the tree of channels: two patterns that match a common channel always have one inside the
//! other. So the patterns that match one channel are in a line from `*` down to the exact channel, and "the most
//! specific" is well defined ([`Pattern::specificity`]).

use crate::name::{name_char, InvalidName};
use std::fmt;

/// The longest channel, in bytes.
pub const MAX_CHANNEL: usize = 256;
/// The most segments in a channel.
pub const MAX_DEPTH: usize = 16;

/// A channel's path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Channel(String);

fn check_path(what: &'static str, given: &str, s: &str) -> Result<(), InvalidName> {
    let bad = |why| Err(InvalidName { what, given: given.to_string(), why });
    if s.is_empty() {
        return bad("it is empty");
    }
    if s.len() > MAX_CHANNEL {
        return bad("it is longer than 256 bytes");
    }
    let mut depth = 0;
    for seg in s.split('/') {
        depth += 1;
        if seg.is_empty() {
            return bad("a segment is empty (a leading, trailing or doubled /)");
        }
        if !seg.chars().all(name_char) {
            return bad("a segment has only ASCII letters, digits and . _ - + @");
        }
        if seg == "." || seg == ".." {
            return bad("a segment is . or ..");
        }
    }
    if depth > MAX_DEPTH {
        return bad("it has more than 16 segments");
    }
    Ok(())
}

impl Channel {
    pub fn new(s: impl Into<String>) -> Result<Channel, InvalidName> {
        let s = s.into();
        check_path("channel", &s, &s)?;
        Ok(Channel(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The number of segments.
    pub fn depth(&self) -> usize {
        self.0.split('/').count()
    }

    /// Whether this channel is `root` or under it.
    pub fn is_within(&self, root: &Channel) -> bool {
        self.0 == root.0 || (self.0.len() > root.0.len() && self.0.starts_with(&root.0) && self.0.as_bytes()[root.0.len()] == b'/')
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for Channel {
    type Err = InvalidName;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Channel::new(s)
    }
}

/// A set of channels: one channel, a subtree, or all.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pattern {
    /// `*`: every channel.
    Any,
    /// `dev/`: `dev` and every channel under it.
    Subtree(Channel),
    /// `dev`: that channel only.
    Exact(Channel),
}

impl Pattern {
    /// Parse `*`, `<channel>/` or `<channel>`.
    pub fn parse(s: &str) -> Result<Pattern, InvalidName> {
        if s == "*" {
            return Ok(Pattern::Any);
        }
        if let Some(root) = s.strip_suffix('/') {
            check_path("channel pattern", s, root)?;
            return Ok(Pattern::Subtree(Channel(root.to_string())));
        }
        check_path("channel pattern", s, s)?;
        Ok(Pattern::Exact(Channel(s.to_string())))
    }

    /// The pattern of exactly one channel.
    pub fn exact(c: &Channel) -> Pattern {
        Pattern::Exact(c.clone())
    }

    /// The pattern of a channel and everything under it.
    pub fn subtree(c: &Channel) -> Pattern {
        Pattern::Subtree(c.clone())
    }

    pub fn matches(&self, c: &Channel) -> bool {
        match self {
            Pattern::Any => true,
            Pattern::Subtree(root) => c.is_within(root),
            Pattern::Exact(x) => x == c,
        }
    }

    /// Whether every channel `other` matches, this matches too.
    pub fn contains(&self, other: &Pattern) -> bool {
        match (self, other) {
            (Pattern::Any, _) => true,
            (_, Pattern::Any) => false,
            (Pattern::Subtree(a), Pattern::Subtree(b) | Pattern::Exact(b)) => b.is_within(a),
            (Pattern::Exact(a), Pattern::Exact(b)) => a == b,
            (Pattern::Exact(_), Pattern::Subtree(_)) => false,
        }
    }

    /// The channels both match, which (patterns nesting) is one of the two, or none.
    pub fn intersect(&self, other: &Pattern) -> Option<Pattern> {
        if self.contains(other) {
            Some(other.clone())
        } else if other.contains(self) {
            Some(self.clone())
        } else {
            None
        }
    }

    /// How specific: of two patterns that match one channel, the greater is inside the other. `*` is 0; a subtree of
    /// depth d is 2d; an exact channel of depth d is 2d + 1 (so `dev` is more specific than `dev/`).
    pub fn specificity(&self) -> usize {
        match self {
            Pattern::Any => 0,
            Pattern::Subtree(c) => 2 * c.depth(),
            Pattern::Exact(c) => 2 * c.depth() + 1,
        }
    }
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Pattern::Any => f.write_str("*"),
            Pattern::Subtree(c) => write!(f, "{c}/"),
            Pattern::Exact(c) => write!(f, "{c}"),
        }
    }
}

impl std::str::FromStr for Pattern {
    type Err = InvalidName;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Pattern::parse(s)
    }
}

impl serde::Serialize for Channel {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for Channel {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Channel::new(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

impl serde::Serialize for Pattern {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Pattern {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Pattern::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(s: &str) -> Channel {
        Channel::new(s).unwrap()
    }
    fn p(s: &str) -> Pattern {
        Pattern::parse(s).unwrap()
    }

    #[test]
    fn channels_are_paths() {
        assert_eq!(ch("dev/reviews").depth(), 2);
        assert!(Channel::new("direct/ada+bob").is_ok());
        for bad in ["", "/dev", "dev/", "dev//x", "dev/*", "a b", "dev/..", &"a/".repeat(16).to_string(), &format!("{}a", "a/".repeat(16))] {
            assert!(Channel::new(bad).is_err(), "{bad:?}");
        }
        assert!(Channel::new(format!("{}a", "a/".repeat(15))).is_ok(), "16 segments");
        assert!(Channel::new("x".repeat(257)).is_err());
        assert!(ch("dev/reviews").is_within(&ch("dev")));
        assert!(ch("dev").is_within(&ch("dev")));
        assert!(!ch("devops").is_within(&ch("dev")), "a subtree is by segment, not by prefix");
        assert!(!ch("dev").is_within(&ch("dev/reviews")));
    }

    #[test]
    fn patterns_match_exact_subtree_and_any() {
        assert!(p("*").matches(&ch("anything/at/all")));
        assert!(p("dev/").matches(&ch("dev")));
        assert!(p("dev/").matches(&ch("dev/reviews")));
        assert!(p("dev/").matches(&ch("dev/a/b")));
        assert!(!p("dev/").matches(&ch("devops")));
        assert!(p("dev/reviews").matches(&ch("dev/reviews")));
        assert!(!p("dev/reviews").matches(&ch("dev/reviews/x")));
        assert!(!p("dev/reviews").matches(&ch("dev")));
        for bad in ["", "/", "**", "dev/*", "dev//", "*/"] {
            assert!(Pattern::parse(bad).is_err(), "{bad:?}");
        }
        for s in ["*", "dev/", "dev/reviews", "direct/ada+bob"] {
            assert_eq!(p(s).to_string(), s);
            assert_eq!(serde_json::from_str::<Pattern>(&serde_json::to_string(&p(s)).unwrap()).unwrap(), p(s));
        }
    }

    #[test]
    fn patterns_nest_and_intersect() {
        assert!(p("*").contains(&p("dev/")));
        assert!(p("dev/").contains(&p("dev/a/")));
        assert!(p("dev/").contains(&p("dev")));
        assert!(p("dev/").contains(&p("dev/a")));
        assert!(!p("dev").contains(&p("dev/")));
        assert!(!p("dev/a/").contains(&p("dev/")));
        assert!(!p("dev/").contains(&p("*")));
        assert_eq!(p("*").intersect(&p("dev/")), Some(p("dev/")));
        assert_eq!(p("dev/a").intersect(&p("dev/")), Some(p("dev/a")));
        assert_eq!(p("dev/").intersect(&p("ops/")), None);
        assert_eq!(p("dev/a").intersect(&p("dev/b")), None);
        assert_eq!(p("dev").intersect(&p("dev/a/")), None);
        // Every pair of patterns that matches a common channel is nested.
        let all = ["*", "dev/", "dev", "dev/a/", "dev/a", "dev/b", "ops/"].map(p);
        let chans = ["dev", "dev/a", "dev/a/x", "dev/b", "ops", "x"].map(ch);
        for a in &all {
            for b in &all {
                for c in &chans {
                    if a.matches(c) && b.matches(c) {
                        assert!(a.contains(b) || b.contains(a), "{a} and {b} both match {c}");
                        let i = a.intersect(b).unwrap();
                        assert!(i.matches(c));
                    }
                    if let Some(i) = a.intersect(b) {
                        assert_eq!(i.matches(c), a.matches(c) && b.matches(c), "{a} ∩ {b} = {i} on {c}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_more_specific_of_two_matching_patterns_is_inside() {
        let order = ["*", "dev/", "dev", "dev/a/", "dev/a"].map(p);
        for w in order.windows(2) {
            assert!(w[0].specificity() < w[1].specificity(), "{} < {}", w[0], w[1]);
        }
        assert!(p("dev/").specificity() < p("dev").specificity(), "the channel itself is more specific than its subtree");
    }
}
