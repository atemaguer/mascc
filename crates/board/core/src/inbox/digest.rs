//! The digest (§7.6): the items an actor has not read, in every channel it may read, in five sections within a
//! budget of title and text bytes, and a count per channel of what did not fit.

use super::*;
use crate::model::Tier;
use crate::store::{ChannelRec, SeqEntry, StoredItem, CHANNEL, CSEQ};
use crate::access::BoardGrants;

/// The most unread items of one channel a digest looks at: older ones are counted in the rest.
pub const MAX_DIGEST_SCAN: u64 = 2_000;

/// A digest being made, before its cursor is known.
pub(crate) struct Built {
    sections: Vec<DigestSection>,
    rest: Vec<(String, u64, Cursor)>,
    bytes: u64,
}

impl Built {
    pub fn finish(self, cursor: Cursor) -> Digest {
        Digest { sections: self.sections, rest: self.rest.into_iter().map(|(channel, count, cursor)| DigestRest { channel, count, cursor }).collect(), bytes: self.bytes, cursor }
    }
}

/// A digest section's order of tiers (§7.6): people's items, then observed facts, then agents' statements.
fn tier_rank(t: Tier) -> u8 {
    match t {
        Tier::Person => 0,
        Tier::Observed => 1,
        Tier::Agent => 2,
    }
}

fn size(i: &Item) -> u64 {
    (i.title.len() + i.text.len()) as u64
}

impl Board {
    /// The first seq of `channel` (1..=`last_seq`) whose item's event is at or after the stream position `from`.
    pub(crate) fn first_cseq_at_or_after(&self, rd: &mut dyn Rd, channel: &str, last_seq: u64, from: u64) -> Result<u64> {
        let (mut lo, mut hi) = (1, last_seq + 1);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e: SeqEntry = get_json(rd, CSEQ, &self.key(&[channel, &crate::store::num(mid)]))?.ok_or_else(|| BoardError::internal(format!("{channel}: no seq {mid}")))?;
            if e.eseq >= from {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        Ok(lo)
    }

    /// The section an unread item goes in (§7.6): the first that takes it, the parts' between the addressed items and
    /// the followed threads. Never by the item's kind.
    fn section_of(me: &Actor, i: &Item, follows: &std::collections::BTreeSet<String>) -> &'static str {
        if i.addresses(me) {
            return sections::ADDRESSED;
        }
        if let Some(s) = crate::part::all().iter().find_map(|p| p.digest_section(me, i)) {
            return s;
        }
        if follows.contains(&i.thread) {
            return sections::FOLLOWING;
        }
        sections::EVIDENCE_NOTES
    }

    pub(crate) fn build_digest(&self, rd: &mut dyn Rd, grants: &BoardGrants, caller: &Caller, rec: &InboxRec, budget: usize) -> Result<Built> {
        let me = caller.actor();
        let mut unread: Vec<StoredItem> = vec![];
        let mut rest: BTreeMap<String, (u64, Cursor)> = BTreeMap::new();
        let (thread_read, follows) = self.thread_states(rd, &me)?;
        for (_, ch) in scan_json::<ChannelRec>(rd, CHANNEL, &self.prefix(&[]))? {
            if self.check_with(grants, caller, Some(&ch.name), Verb::Read).is_err() {
                continue;
            }
            let from = rec.unread_from(&ch.name);
            let first = self.first_cseq_at_or_after(rd, &ch.name, ch.last_seq, from)?;
            if first > ch.last_seq {
                continue;
            }
            let start = first.max((ch.last_seq + 1).saturating_sub(MAX_DIGEST_SCAN));
            if start > first {
                let (r, s) = rec.at(&ch.name).unwrap_or((1, 1));
                rest.insert(ch.name.clone(), (start - first, Cursor::new(self.inner.tag, r, s)));
            }
            for n in start..=ch.last_seq {
                let e: SeqEntry = get_json(rd, CSEQ, &self.key(&[&ch.name, &crate::store::num(n)]))?.ok_or_else(|| BoardError::internal(format!("{}: no seq {n}", ch.name)))?;
                let s = self.load(rd, &e.id)?;
                if s.item.author == me || s.item.deleted || thread_read.get(&s.item.thread).is_some_and(|&at| s.posted_seq < at) {
                    continue;
                }
                unread.push(s);
            }
        }
        unread.sort_by_key(|s| s.posted_seq);
        let names = sections::all();
        let mut by_section: Vec<Vec<StoredItem>> = vec![vec![]; names.len()];
        for s in unread {
            let name = Self::section_of(&me, &s.item, &follows);
            let at = names.iter().position(|n| *n == name).ok_or_else(|| BoardError::internal(format!("no digest section {name}")))?;
            by_section[at].push(s);
        }
        let mut bytes = 0u64;
        let mut sections = vec![];
        for (name, mut items) in names.iter().zip(by_section) {
            // By tier (a person's statement, an observed fact, an agent's statement), then newest first.
            items.sort_by(|a, b| tier_rank(a.item.tier).cmp(&tier_rank(b.item.tier)).then(b.posted_seq.cmp(&a.posted_seq)));
            let mut kept = vec![];
            for s in items {
                let n = size(&s.item);
                if bytes + n <= budget as u64 {
                    bytes += n;
                    kept.push(s.item);
                } else {
                    let before = Cursor::new(self.inner.tag, s.posted_rev, s.posted_seq);
                    let e = rest.entry(s.item.channel.clone()).or_insert((0, before));
                    e.0 += 1;
                    if before.seq < e.1.seq {
                        e.1 = before;
                    }
                }
            }
            sections.push(DigestSection { name: name.to_string(), items: kept });
        }
        Ok(Built { sections, rest: rest.into_iter().map(|(c, (n, cur))| (c, n, cur)).collect(), bytes })
    }
}
