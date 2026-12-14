//! Short keys (spec/board.md §15.1): every item's `<channel>-<seq>` (`dev-12`, `dev/reviews-3`, `direct/ada+bob-2`),
//! its channel and its number in it. The server sets it with `seq`; it is unique on the board and never changes.
//! Wherever a request names an item by id it may give a key instead: the core resolves it by `(channel, seq)` through
//! the channel's seq index (`board.cseq`), in the request's transaction, with `read` on the channel. A write stores the
//! id the key resolved to, never the key.

use crate::access::Caller;
use crate::channel;
use crate::error::{BoardError, Result};
use crate::filter::ItemFilter;
use crate::model::Ref;
use crate::store::{get_json, num, Rd, SeqEntry, CSEQ};
use crate::Board;
use mascc_identity::Verb;
use std::borrow::Cow;

/// The key of the item at `seq` in `channel`.
pub fn key_of(channel: &str, seq: u64) -> String {
    format!("{channel}-{seq}")
}

/// A short key's channel and seq, or None when `s` is not a key (an id the board makes never is one). A key splits at
/// its last `-`: after it the decimal seq (no sign, no leading zero), before it a channel (§2.2).
pub fn parse_key(s: &str) -> Option<(&str, u64)> {
    let (ch, n) = s.rsplit_once('-')?;
    let b = n.as_bytes();
    if b.is_empty() || b[0] == b'0' || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let seq: u64 = n.parse().ok()?;
    channel::parse(ch).ok()?;
    Some((ch, seq))
}

impl Board {
    /// An item id, or a short key resolved to its item's id (needs `read` on the key's channel). A key that names no
    /// item fails with `not-found` reason `item`; anything else is returned as it is, for the caller's own checks.
    pub(crate) fn resolve_id(&self, rd: &mut dyn Rd, caller: &Caller, s: &str) -> Result<String> {
        let Some((ch, seq)) = parse_key(s) else {
            return Ok(s.to_string());
        };
        self.check(rd, caller, Some(ch), Verb::Read)?;
        match get_json::<SeqEntry>(rd, CSEQ, &self.key(&[ch, &num(seq)]))? {
            Some(e) => Ok(e.id),
            None => Err(BoardError::not_found("item", format!("no item {s} on this board"))),
        }
    }

    /// [`Board::resolve_id`] in a snapshot of its own, for a call that names its item before its transaction (a key
    /// never changes, so this is the item the transaction would find); no snapshot for an id.
    pub(crate) fn resolve_now<'a>(&self, caller: &Caller, s: &'a str) -> Result<Cow<'a, str>> {
        if parse_key(s).is_none() {
            return Ok(Cow::Borrowed(s));
        }
        let (id, _) = self.snapshot(|rd| self.resolve_id(rd, caller, s)).map_err(|e| self.fail(e))?;
        Ok(Cow::Owned(id))
    }

    /// An item filter whose `item:<key>` refs are resolved to `item:<id>`, as the refs it matches are stored (in a
    /// snapshot of its own); None when it has no such ref.
    pub(crate) fn filter_refs_now(&self, caller: &Caller, f: &ItemFilter) -> Result<Option<ItemFilter>> {
        let keyed = |r: &String| r.strip_prefix("item:").is_some_and(|v| parse_key(v).is_some());
        if !f.refs.iter().any(keyed) {
            return Ok(None);
        }
        let (refs, _) = self
            .snapshot(|rd| {
                f.refs
                    .iter()
                    .map(|r| match r.strip_prefix("item:") {
                        Some(v) if keyed(r) => Ok(format!("item:{}", self.resolve_id(rd, caller, v)?)),
                        _ => Ok(r.clone()),
                    })
                    .collect::<Result<Vec<String>>>()
            })
            .map_err(|e| self.fail(e))?;
        Ok(Some(ItemFilter { refs, ..f.clone() }))
    }

    /// Every id or key of `ids`, resolved.
    pub(crate) fn resolve_ids(&self, rd: &mut dyn Rd, caller: &Caller, ids: &[String]) -> Result<Vec<String>> {
        ids.iter().map(|s| self.resolve_id(rd, caller, s)).collect()
    }

    /// `refs` with the value of every `item` ref given as a key replaced by the id it names.
    pub(crate) fn resolve_refs(&self, rd: &mut dyn Rd, caller: &Caller, refs: &[Ref]) -> Result<Vec<Ref>> {
        refs.iter()
            .map(|r| {
                let mut r = r.clone();
                if r.kind == "item" {
                    r.value = self.resolve_id(rd, caller, &r.value)?;
                }
                Ok(r)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing() {
        assert_eq!(parse_key("dev-12"), Some(("dev", 12)));
        assert_eq!(parse_key("dev/reviews-3"), Some(("dev/reviews", 3)));
        assert_eq!(parse_key("my-team-7"), Some(("my-team", 7)));
        assert_eq!(parse_key("direct/ada+bob-2"), Some(("direct/ada+bob", 2)));
        assert_eq!(key_of("dev/reviews", 3), "dev/reviews-3");
        for not in ["dev", "dev-", "dev-0", "dev-012", "dev-+1", "Dev-1", "-1", "dev-1a", "01M95XNTTQG15MTP5KV312JDSZ", "board:x/01M9-1", "dev-99999999999999999999999"] {
            assert_eq!(parse_key(not), None, "{not}");
        }
        assert_eq!(parse_key(&crate::ids::new_id(5)), None);
    }
}
