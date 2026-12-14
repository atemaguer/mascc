//! Cursors (spec/board.md §8.3): opaque positions in a board's event log, between two events.
//!
//! A board's events are one kernel stream, so the stream's sequence orders them, and the tenant's revision says where
//! the kernel's log must be read from. A cursor is the pair "the next event has a revision ≥ `revision` and a sequence
//! ≥ `seq`", tagged with a hash of the board's address so that a cursor of one board is refused by another. Its text
//! is `bc1.<tag>.<revision>.<seq>`; clients must treat it as opaque.

use crate::error::{BoardError, Result};
use std::fmt;

const PREFIX: &str = "bc1";

/// The cursor a client may write itself: the log's start (its oldest event kept), for `Events` and `Wait` (§8.3).
pub const START: &str = "start";

/// A position in a board's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cursor {
    pub(crate) tag: u64,
    /// Events at this position or after have at least this revision...
    pub(crate) revision: u64,
    /// ... and at least this sequence in the board's stream.
    pub(crate) seq: u64,
}

impl Cursor {
    pub(crate) fn new(tag: u64, revision: u64, seq: u64) -> Cursor {
        Cursor { tag, revision: revision.max(1), seq: seq.max(1) }
    }

    /// Whether the event at (`revision`, `seq`) is at or after this position.
    pub(crate) fn admits(&self, seq: u64) -> bool {
        seq >= self.seq
    }

    /// Parse a cursor's text, for the board with `tag`. Not a cursor: None (the caller may try an item id).
    pub(crate) fn parse(s: &str, tag: u64) -> Option<Result<Cursor>> {
        let rest = s.strip_prefix(PREFIX)?.strip_prefix('.')?;
        let parts: Vec<&str> = rest.split('.').collect();
        let bad = || BoardError::invalid("cursor", format!("{s:?} is not a cursor of this board"));
        if parts.len() != 3 {
            return Some(Err(bad()));
        }
        let parsed = (u64::from_str_radix(parts[0], 16), parts[1].parse::<u64>(), parts[2].parse::<u64>());
        Some(match parsed {
            (Ok(t), Ok(r), Ok(q)) if t == tag => Ok(Cursor::new(t, r, q)),
            _ => Err(bad()),
        })
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}.{:016x}.{}.{}", self.tag, self.revision, self.seq)
    }
}

impl serde::Serialize for Cursor {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// A cursor read back from the board's own records (answers kept for idempotent replays): any tag is accepted here;
/// a cursor from a client is parsed with [`Cursor::parse`], which checks the board's.
impl<'de> serde::Deserialize<'de> for Cursor {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Cursor, D::Error> {
        let s = String::deserialize(d)?;
        let tag = s.strip_prefix("bc1.").and_then(|r| r.split('.').next()).and_then(|t| u64::from_str_radix(t, 16).ok());
        match tag.and_then(|t| Cursor::parse(&s, t)) {
            Some(Ok(c)) => Ok(c),
            _ => Err(serde::de::Error::custom(format!("{s:?} is not a cursor"))),
        }
    }
}

/// The tag of a board's address: FNV-1a over `org/project/board`.
pub(crate) fn tag_of(address: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in address.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_tag() {
        let c = Cursor::new(tag_of("local/local/main"), 12, 40);
        let s = c.to_string();
        assert_eq!(Cursor::parse(&s, c.tag).unwrap().unwrap(), c);
        let e = Cursor::parse(&s, tag_of("local/local/other")).unwrap().unwrap_err();
        assert!(e.is(crate::Code::Invalid, "cursor"));
        assert!(Cursor::parse("01JABC", c.tag).is_none());
        assert!(Cursor::parse("bc1.zz", c.tag).unwrap().is_err());
    }
}
