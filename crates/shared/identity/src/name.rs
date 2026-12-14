//! Names: what an organisation, a project, a principal, a profile and a key id may be called.

use std::fmt;

/// The longest name, in bytes.
pub const MAX_NAME: usize = 128;

/// Why a name, a channel or a pattern was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidName {
    /// What was being named (`organisation`, `channel`, …).
    pub what: &'static str,
    /// The text that was refused.
    pub given: String,
    /// What is wrong with it.
    pub why: &'static str,
}

impl fmt::Display for InvalidName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a valid {}: {}", self.given, self.what, self.why)
    }
}

impl std::error::Error for InvalidName {}

/// A character allowed in a name or a channel segment: ASCII letters and digits, `.`, `_`, `-`, `+`, `@`.
pub(crate) fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@')
}

/// Check a name: 1 to [`MAX_NAME`] bytes of [`name_char`]s, not `.` or `..`.
pub(crate) fn check(what: &'static str, s: &str) -> Result<(), InvalidName> {
    let bad = |why| Err(InvalidName { what, given: s.to_string(), why });
    if s.is_empty() {
        return bad("it is empty");
    }
    if s.len() > MAX_NAME {
        return bad("it is longer than 128 bytes");
    }
    if !s.chars().all(name_char) {
        return bad("only ASCII letters, digits and . _ - + @ are allowed");
    }
    if s == "." || s == ".." {
        return bad("it is a relative path");
    }
    Ok(())
}

/// A checked name, as a newtype with `new`, `as_str`, `Display`, and serde as a string.
macro_rules! name_type {
    ($(#[$m:meta])* $t:ident, $what:literal) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $t(String);

        impl $t {
            pub fn new(s: impl Into<String>) -> Result<Self, $crate::name::InvalidName> {
                let s = s.into();
                $crate::name::check($what, &s)?;
                Ok($t(s))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::str::FromStr for $t {
            type Err = $crate::name::InvalidName;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                $t::new(s)
            }
        }

        impl serde::Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.0)
            }
        }

        impl<'de> serde::Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                $t::new(s).map_err(serde::de::Error::custom)
            }
        }
    };
}

pub(crate) use name_type;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked() {
        assert!(check("x", "ada").is_ok());
        assert!(check("x", "ada.lovelace@example.org").is_ok());
        assert!(check("x", "fx-3_b+c").is_ok());
        assert!(check("x", "").is_err());
        assert!(check("x", "a b").is_err());
        assert!(check("x", "a/b").is_err());
        assert!(check("x", "a:b").is_err());
        assert!(check("x", "*").is_err());
        assert!(check("x", "..").is_err());
        assert!(check("x", "é").is_err());
        assert!(check("x", &"a".repeat(128)).is_ok());
        let e = check("x", &"a".repeat(129)).unwrap_err();
        assert!(e.to_string().contains("128"), "{e}");
    }
}
