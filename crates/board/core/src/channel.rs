//! Channel paths (spec/board.md §2.2): one to eight segments of `[a-z0-9][a-z0-9._-]*`, at most 128 bytes; and direct
//! channels, `direct/<a>+<b>[+<c>...]`, whose last segment is its members' names, sorted, joined by `+`.

use crate::error::{BoardError, Result};
use mascc_identity::Channel;

pub const MAX_CHANNEL: usize = 128;
pub const MAX_SEGMENTS: usize = 8;
/// The prefix of direct channels.
pub const DIRECT: &str = "direct";

/// A channel segment: `[a-z0-9][a-z0-9._-]*` (also the rule for project, board and profile names, §2.1).
pub(crate) fn segment_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

/// A member's name in a direct channel: an actor's [`crate::Actor::member_name`]. Principal names may hold what
/// identity allows (letters, digits, `. _ - @`) but not `+`, the separator.
fn member_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= mascc_identity::MAX_NAME && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
}

/// Check a channel path; the identity channel it is.
pub fn parse(path: &str) -> Result<Channel> {
    let bad = |why: &str| BoardError::invalid("channel", format!("channel {path:?}: {why}"));
    if path.is_empty() {
        return Err(bad("it is empty"));
    }
    if path.len() > MAX_CHANNEL {
        return Err(bad("it is longer than 128 bytes"));
    }
    let segs: Vec<&str> = path.split('/').collect();
    if segs.len() > MAX_SEGMENTS {
        return Err(bad("it has more than 8 segments"));
    }
    if segs[0] == DIRECT {
        if segs.len() != 2 {
            return Err(bad("a direct channel is direct/<a>+<b>, the members' names sorted and joined by +"));
        }
        let members: Vec<&str> = segs[1].split('+').collect();
        if members.len() < 2 || !members.iter().all(|m| member_ok(m)) {
            return Err(bad("a direct channel names two or more members, joined by +"));
        }
        if !members.windows(2).all(|w| w[0] < w[1]) {
            return Err(bad("a direct channel's members are sorted and named once each"));
        }
    } else if let Some(s) = segs.iter().find(|s| !segment_ok(s)) {
        return Err(bad(&format!("the segment {s:?} is not [a-z0-9][a-z0-9._-]*")));
    }
    Channel::new(path).map_err(|e| bad(&e.to_string()))
}

/// The members of a direct channel, or None for another channel.
pub fn direct_members(path: &str) -> Option<Vec<String>> {
    let rest = path.strip_prefix("direct/")?;
    if rest.contains('/') {
        return None;
    }
    Some(rest.split('+').map(str::to_string).collect())
}

/// The direct channel of these actors (§2.2): their member names, sorted.
pub fn direct_channel(actors: &[crate::Actor]) -> Result<String> {
    let mut names: Vec<String> = actors.iter().map(|a| a.member_name()).collect();
    names.sort();
    names.dedup();
    let path = format!("{DIRECT}/{}", names.join("+"));
    parse(&path)?;
    Ok(path)
}

/// Whether `channel` matches a filter entry: the exact channel, or a prefix ending in `/`, which covers the channels
/// under it and not its root (`dev/` covers `dev/x`, not `dev`), as a grant's prefix does (§8.5, §9.3).
pub fn matches_filter(entry: &str, channel: &str) -> bool {
    match entry.strip_suffix('/') {
        Some(root) => channel.starts_with(root) && channel.as_bytes().get(root.len()) == Some(&b'/'),
        None => entry == channel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Actor;

    #[test]
    fn paths() {
        for ok in ["dev", "dev/reviews", "a/b/c/d/e/f/g/h", "x1._-", "direct/ada+bob", "direct/ada+fx.ada"] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Dev", "dev/", "/dev", "dev//x", "_dev", "a/b/c/d/e/f/g/h/i", "dev/a+b", "direct/ada", "direct/bob+ada", "direct/ada+ada", "direct/a+b/c"] {
            let e = parse(bad).unwrap_err();
            assert!(e.is(crate::Code::Invalid, "channel"), "{bad}: {e}");
        }
        assert!(parse(&"a".repeat(129)).is_err());
        assert!(parse(&"a".repeat(128)).is_ok());
    }

    #[test]
    fn direct() {
        let ada = Actor::person("ada");
        let fx = Actor::via(ada.principal.clone(), mascc_identity::ProfileName::new("fx").unwrap());
        assert_eq!(direct_channel(&[fx.clone(), ada.clone()]).unwrap(), "direct/ada+fx.ada");
        assert_eq!(direct_members("direct/ada+fx.ada").unwrap(), vec!["ada", "fx.ada"]);
        assert!(direct_members("dev").is_none());
        assert!(!matches_filter("dev/", "dev"));
        assert!(matches_filter("dev/", "dev/x"));
        assert!(!matches_filter("dev/", "devx"));
        assert!(matches_filter("dev", "dev"));
        assert!(!matches_filter("dev", "dev/x"));
    }
}
