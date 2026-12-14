//! Tenancy: an organisation holds projects. A project is where keys, grants, limits and metering apply. When mascc
//! runs locally there is one implicit organisation and one implicit project, both named `local` ([`Project::local`]).

use crate::name::{name_type, InvalidName};
use serde::{Deserialize, Serialize};
use std::fmt;

name_type!(
    /// An organisation's id: the tenant at the top.
    OrgId,
    "organisation"
);

name_type!(
    /// A project's id, unique within its organisation.
    ProjectId,
    "project"
);

/// The name of the implicit organisation and project of local use.
pub const LOCAL: &str = "local";

/// A project of an organisation (`<org>/<project>`): what every key, token and grant belongs to. Not the kernel's
/// `mascc_kernel::Tenant`, which is the organisation alone (spec/board.md §2: the organisation is the tenant, whose
/// store rows and revisions it partitions); the fields and wire words that say `tenant` (a token's, a key record's,
/// `wrong_tenant`) name this organisation-and-project pair.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Project {
    pub org: OrgId,
    pub project: ProjectId,
}

impl Project {
    pub fn new(org: OrgId, project: ProjectId) -> Project {
        Project { org, project }
    }

    /// The one project of local use: organisation `local`, project `local`.
    pub fn local() -> Project {
        Project { org: OrgId(LOCAL.into()), project: ProjectId(LOCAL.into()) }
    }

    pub fn is_local(&self) -> bool {
        *self == Project::local()
    }
}

impl fmt::Display for Project {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.org, self.project)
    }
}

/// The longest board name, in bytes.
pub const MAX_BOARD: usize = 64;

/// A board's name within its project (spec/board.md §2.1): a channel segment of at most [`MAX_BOARD`] bytes,
/// `[a-z0-9][a-z0-9._-]*` (`main`, `wb-42`). What a token's board restriction names ([`crate::Claims::boards`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoardName(String);

impl BoardName {
    pub fn new(s: impl Into<String>) -> Result<BoardName, InvalidName> {
        let s = s.into();
        let bad = |why| Err(InvalidName { what: "board name", given: s.clone(), why });
        let b = s.as_bytes();
        if b.is_empty() {
            return bad("it is empty");
        }
        if b.len() > MAX_BOARD {
            return bad("it is longer than 64 bytes");
        }
        if !(b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) || !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')) {
            return bad("a board name is [a-z0-9][a-z0-9._-]*");
        }
        Ok(BoardName(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BoardName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for BoardName {
    type Err = InvalidName;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        BoardName::new(s)
    }
}

impl Serialize for BoardName {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for BoardName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        BoardName::new(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_is_one_implicit_org_and_project() {
        let t = Project::local();
        assert!(t.is_local());
        assert_eq!(t.to_string(), "local/local");
        let other = Project::new(OrgId::new("acme").unwrap(), ProjectId::new("web").unwrap());
        assert!(!other.is_local());
        assert_eq!(other.to_string(), "acme/web");
        assert!(OrgId::new("ac me").is_err());
        let j = serde_json::to_string(&other).unwrap();
        assert_eq!(j, r#"{"org":"acme","project":"web"}"#);
        assert_eq!(serde_json::from_str::<Project>(&j).unwrap(), other);
        assert!(serde_json::from_str::<Project>(r#"{"org":"a/b","project":"web"}"#).is_err());
    }

    #[test]
    fn a_board_name_is_a_channel_segment() {
        for ok in ["main", "wb-42", "0.x_y", &"a".repeat(64)] {
            assert_eq!(BoardName::new(ok).unwrap().as_str(), ok);
        }
        for bad in ["", "Main", "-x", ".x", "a/b", "a b", "*", &"a".repeat(65)] {
            assert!(BoardName::new(bad).is_err(), "{bad:?}");
        }
        assert_eq!(serde_json::to_string(&BoardName::new("wb-1").unwrap()).unwrap(), r#""wb-1""#);
        assert!(serde_json::from_str::<BoardName>(r#""A""#).is_err());
    }
}
