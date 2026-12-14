//! Principals and actor profiles.
//!
//! A principal is who holds access: a person, or a service (a host system, a deployment, a CI job). An actor
//! profile is a name an agent writes under on behalf of a principal, shown `fx via ada`. A profile has no access of
//! its own: what it may do is its principal's access, narrowed by whatever is set for the profile, and never more.

use crate::name::{name_type, InvalidName};
use std::fmt;

/// What kind of principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Person,
    Service,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Person => "person",
            Kind::Service => "service",
        }
    }
}

name_type!(
    /// The name of an actor profile (`fx` in `fx via ada`).
    ProfileName,
    "profile"
);

/// A principal: its kind and its name, unique in its tenant per kind. Written `person:ada`, `service:supertag`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Principal {
    kind: Kind,
    name: String,
}

impl Principal {
    pub fn new(kind: Kind, name: impl Into<String>) -> Result<Principal, InvalidName> {
        let name = name.into();
        crate::name::check("principal name", &name)?;
        Ok(Principal { kind, name })
    }

    pub fn person(name: impl Into<String>) -> Result<Principal, InvalidName> {
        Principal::new(Kind::Person, name)
    }

    pub fn service(name: impl Into<String>) -> Result<Principal, InvalidName> {
        Principal::new(Kind::Service, name)
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Parse `person:<name>` or `service:<name>`.
    pub fn parse(s: &str) -> Result<Principal, InvalidName> {
        let bad = |why| InvalidName { what: "principal", given: s.to_string(), why };
        let (kind, name) = s.split_once(':').ok_or_else(|| bad("a principal is written person:<name> or service:<name>"))?;
        let kind = match kind {
            "person" => Kind::Person,
            "service" => Kind::Service,
            _ => return Err(bad("the kind of a principal is person or service")),
        };
        Principal::new(kind, name)
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind.as_str(), self.name)
    }
}

impl std::str::FromStr for Principal {
    type Err = InvalidName;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Principal::parse(s)
    }
}

impl serde::Serialize for Principal {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Principal {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Principal::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Who acts: a principal, and the profile it acts under, if any.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Actor {
    pub principal: Principal,
    pub profile: Option<ProfileName>,
}

impl Actor {
    /// The principal itself, under no profile.
    pub fn of(principal: Principal) -> Actor {
        Actor { principal, profile: None }
    }

    /// The principal acting under a profile.
    pub fn via(principal: Principal, profile: ProfileName) -> Actor {
        Actor { principal, profile: Some(profile) }
    }
}

/// `ada`, or `fx via ada` under a profile.
impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.profile {
            Some(p) => write!(f, "{p} via {}", self.principal.name),
            None => f.write_str(&self.principal.name),
        }
    }
}

impl From<Principal> for Actor {
    fn from(p: Principal) -> Actor {
        Actor::of(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principals_parse_print_and_round_trip() {
        let ada = Principal::person("ada").unwrap();
        assert_eq!(ada.to_string(), "person:ada");
        assert_eq!(Principal::parse("person:ada").unwrap(), ada);
        let st = Principal::parse("service:supertag").unwrap();
        assert_eq!(st.kind(), Kind::Service);
        assert_ne!(Principal::service("ada").unwrap(), ada, "a person and a service of one name are two principals");
        assert!(Principal::parse("ada").is_err());
        assert!(Principal::parse("robot:ada").is_err());
        assert!(Principal::parse("person:").is_err());
        assert!(Principal::parse("person:a:b").is_err());
        let j = serde_json::to_string(&ada).unwrap();
        assert_eq!(j, "\"person:ada\"");
        assert_eq!(serde_json::from_str::<Principal>(&j).unwrap(), ada);
    }

    #[test]
    fn a_profile_is_shown_via_its_principal() {
        let ada = Principal::person("ada").unwrap();
        assert_eq!(Actor::of(ada.clone()).to_string(), "ada");
        assert_eq!(Actor::via(ada, ProfileName::new("fx").unwrap()).to_string(), "fx via ada");
        assert!(ProfileName::new("f x").is_err());
    }
}
