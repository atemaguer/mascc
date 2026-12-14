//! Verbs: what a capability or a grant allows on a channel.

use std::fmt;

/// One thing a principal may do on a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verb {
    /// Read items, threads and events.
    Read,
    /// Write items and replies.
    Post,
    /// Set and clear labels.
    Label,
    /// Claim tasks (and renew and settle the claim).
    Claim,
    /// Assign tasks to others (owner, delegate, `for`).
    Assign,
    /// Sync the channel with another platform.
    Sync,
    /// Manage the channel: its grants, its settings, deletion.
    Manage,
}

impl Verb {
    pub const ALL: [Verb; 7] = [Verb::Read, Verb::Post, Verb::Label, Verb::Claim, Verb::Assign, Verb::Sync, Verb::Manage];

    pub fn as_str(self) -> &'static str {
        match self {
            Verb::Read => "read",
            Verb::Post => "post",
            Verb::Label => "label",
            Verb::Claim => "claim",
            Verb::Assign => "assign",
            Verb::Sync => "sync",
            Verb::Manage => "manage",
        }
    }

    pub fn parse(s: &str) -> Option<Verb> {
        Verb::ALL.into_iter().find(|v| v.as_str() == s)
    }

    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

impl fmt::Display for Verb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of verbs. Written as names joined by commas (`read,post`), `all`, or the empty string for none.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Verbs(u8);

impl Verbs {
    pub const NONE: Verbs = Verbs(0);
    pub const ALL: Verbs = Verbs(0b111_1111);

    pub fn of(verbs: &[Verb]) -> Verbs {
        Verbs(verbs.iter().fold(0, |a, v| a | v.bit()))
    }

    pub fn has(self, v: Verb) -> bool {
        self.0 & v.bit() != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn and(self, other: Verbs) -> Verbs {
        Verbs(self.0 & other.0)
    }

    pub fn or(self, other: Verbs) -> Verbs {
        Verbs(self.0 | other.0)
    }

    /// The verbs of `self` that are not in `other`.
    pub fn minus(self, other: Verbs) -> Verbs {
        Verbs(self.0 & !other.0)
    }

    /// Whether every verb of `self` is in `other`.
    pub fn is_subset_of(self, other: Verbs) -> bool {
        self.0 & !other.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Verb> {
        Verb::ALL.into_iter().filter(move |v| self.has(*v))
    }

    /// Parse `read,post`, `all`, or `` (none). Spaces around names are ignored.
    pub fn parse(s: &str) -> Result<Verbs, String> {
        let s = s.trim();
        if s == "all" {
            return Ok(Verbs::ALL);
        }
        let mut out = Verbs::NONE;
        for name in s.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            let v = Verb::parse(name).ok_or_else(|| format!("{name:?} is not a verb (read, post, label, claim, assign, sync, manage)"))?;
            out = out.or(Verbs::of(&[v]));
        }
        Ok(out)
    }
}

impl From<Verb> for Verbs {
    fn from(v: Verb) -> Verbs {
        Verbs(v.bit())
    }
}

impl fmt::Display for Verbs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Verbs::ALL {
            return f.write_str("all");
        }
        let names: Vec<&str> = self.iter().map(Verb::as_str).collect();
        f.write_str(&names.join(","))
    }
}

impl fmt::Debug for Verbs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("Verbs(none)");
        }
        write!(f, "Verbs({self})")
    }
}

impl serde::Serialize for Verbs {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Verbs {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Verbs::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbs_parse_print_and_combine() {
        let rp = Verbs::parse("read, post").unwrap();
        assert!(rp.has(Verb::Read) && rp.has(Verb::Post) && !rp.has(Verb::Claim));
        assert_eq!(rp.to_string(), "read,post");
        assert_eq!(Verbs::parse("all").unwrap(), Verbs::ALL);
        assert_eq!(Verbs::ALL.to_string(), "all");
        assert_eq!(Verbs::parse("").unwrap(), Verbs::NONE);
        assert_eq!(Verbs::NONE.to_string(), "");
        assert!(Verbs::parse("read,write").unwrap_err().contains("write"));
        assert_eq!(Verbs::of(&Verb::ALL), Verbs::ALL);
        for v in Verb::ALL {
            assert_eq!(Verb::parse(v.as_str()), Some(v));
        }
        let c = Verbs::of(&[Verb::Claim, Verb::Read]);
        assert_eq!(rp.and(c), Verbs::from(Verb::Read));
        assert_eq!(rp.or(c).to_string(), "read,post,claim");
        assert!(Verbs::from(Verb::Read).is_subset_of(rp));
        assert!(!c.is_subset_of(rp));
        assert!(Verbs::NONE.is_subset_of(Verbs::NONE));
        assert_eq!(rp.minus(c), Verbs::from(Verb::Post));
        assert_eq!(serde_json::to_string(&rp).unwrap(), "\"read,post\"");
    }
}
