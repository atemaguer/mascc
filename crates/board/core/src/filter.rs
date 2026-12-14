//! Filters of `Read` and `Threads` (spec/board.md §8.6) and the indexes that answer them.
//!
//! An [`ItemFilter`] keeps the items (for `Threads`, the threads whose root) it matches: every list that is not empty
//! must match. The board answers a filter from an index where it can and checks every candidate against the whole
//! filter, so the index only narrows.
//!
//! | Table | Key after the scope | Value |
//! |---|---|---|
//! | `board.ix.label` | `<channel>|<key>|<value>|<id>` | the item's event position and thread |
//! | `board.ix.ref` | `<channel>|<kind>|<value>|<id>` | the same |
//! | `board.ix.author` | `<channel>|<actor>|<id>` | the same |
//! | `board.ix` | (none) | that the board's indexes are complete |
//! | `board.ix.at` | (none) | while a backfill is under way: the key of the last item it indexed |
//!
//! Values, ref kinds and actors are escaped (`%` and `|`), so a prefix ends where its part ends. The indexes are
//! kernel records, as everything of the board: SQLite and Postgres serve a prefix by their records' primary key, the
//! in-memory store from its ordered map. They are kept in [`Board::save`], in the write that changes the item. A
//! board written before they existed gets them from its writes after: each indexes the next [`BACKFILL_ITEMS`] of
//! its items, in key order from where the last stopped (`board.ix.at`), until the marker `board.ix` says they are
//! complete; until then a filter is answered by reading the channel. In bounded steps because a write holds the
//! tenant's lock until it commits and a write's records are each a round trip on Postgres: indexing a board of 10000
//! items (40000 records) in one write took 2.5 s on a local Postgres, tens of seconds at a hosted database's round
//! trip, past the other writers' lock timeout. An item a write changes meanwhile is indexed by that write, so the
//! indexes of the items behind the cursor and of every item written since stay right.

use crate::error::{BoardError, Result};
use crate::inbox::actor_key;
use crate::model::{Actor, Item};
use crate::store::{decode, get_json, scan_json, Ctx, Rd, StoredItem, ITEM};
use crate::Board;
use serde::{Deserialize, Serialize};

pub(crate) const IX_LABEL: &str = "board.ix.label";
pub(crate) const IX_REF: &str = "board.ix.ref";
pub(crate) const IX_AUTHOR: &str = "board.ix.author";
/// Key: the board's scope. Present once the board's indexes hold every item.
pub(crate) const IX_MARK: &str = "board.ix";
/// Key: the board's scope. While the backfill is under way, the key of the last item it has indexed.
pub(crate) const IX_AT: &str = "board.ix.at";
/// The most items of a board without indexes that one write indexes (about four records each).
pub(crate) const BACKFILL_ITEMS: usize = 500;

/// The most entries of each list of a filter.
pub const MAX_FILTER_ENTRIES: usize = 32;

/// What `Read` and `Threads` keep (§8.6): an item matches when every list that is not empty matches. Build with
/// `..Default::default()`: fields may be added.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ItemFilter {
    /// `key=value`, or `key` for any value: all must match.
    pub labels: Vec<String>,
    /// `kind:value` (a ref of that kind and value; the value may hold `:`), or `kind` for any value: all must match.
    pub refs: Vec<String>,
    /// One of these actors wrote it (exactly: a principal without a profile is not its profiles).
    pub authors: Vec<Actor>,
    /// One of these kinds: an item kind (`message`, `task`) or a message kind (`ask`, `note`, ...).
    pub kinds: Vec<String>,
}

impl ItemFilter {
    pub fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.refs.is_empty() && self.authors.is_empty() && self.kinds.is_empty()
    }

    pub fn label(mut self, l: impl Into<String>) -> ItemFilter {
        self.labels.push(l.into());
        self
    }

    pub fn reference(mut self, r: impl Into<String>) -> ItemFilter {
        self.refs.push(r.into());
        self
    }

    pub fn author(mut self, a: Actor) -> ItemFilter {
        self.authors.push(a);
        self
    }

    pub fn kind(mut self, k: impl Into<String>) -> ItemFilter {
        self.kinds.push(k.into());
        self
    }

    /// Refuse a filter that cannot match as written: `invalid` reason `field`.
    pub(crate) fn check(&self) -> Result<()> {
        for (what, n) in [("labels", self.labels.len()), ("refs", self.refs.len()), ("authors", self.authors.len()), ("kinds", self.kinds.len())] {
            if n > MAX_FILTER_ENTRIES {
                return Err(BoardError::too_large(format!("filter {what}: {n}, at most {MAX_FILTER_ENTRIES}")));
            }
        }
        if let Some(l) = self.labels.iter().find(|l| l.split_once('=').map_or(l.as_str(), |(k, _)| k).is_empty()) {
            return Err(BoardError::field(format!("filter labels: {l:?} has no key (key=value, or key)")));
        }
        if let Some(r) = self.refs.iter().find(|r| r.split_once(':').map_or(r.as_str(), |(k, _)| k).is_empty()) {
            return Err(BoardError::field(format!("filter refs: {r:?} has no kind (kind:value, or kind)")));
        }
        if self.kinds.iter().any(|k| k.is_empty()) {
            return Err(BoardError::field("filter kinds: an empty kind"));
        }
        Ok(())
    }

    pub fn matches(&self, item: &Item) -> bool {
        let label_ok = |l: &String| match l.split_once('=') {
            Some((k, v)) => item.labels.get(k).is_some_and(|x| x == v),
            None => item.labels.contains_key(l),
        };
        let ref_ok = |r: &String| match r.split_once(':') {
            Some((k, v)) => item.refs.iter().any(|x| x.kind == k && x.value == v),
            None => item.refs.iter().any(|x| x.kind == *r),
        };
        self.labels.iter().all(label_ok)
            && self.refs.iter().all(ref_ok)
            && (self.authors.is_empty() || self.authors.contains(&item.author))
            && (self.kinds.is_empty() || self.kinds.iter().any(|k| *k == item.kind || item.message_kind.as_deref() == Some(k.as_str())))
    }
}

/// An index entry's value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IxEntry {
    /// The stream position of the item's `item.posted`.
    pub eseq: u64,
    pub thread: String,
}

/// A candidate from an index: the item's id, position and thread.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub id: String,
    pub eseq: u64,
    pub thread: String,
}

impl Candidate {
    pub fn is_root(&self) -> bool {
        self.id == self.thread
    }
}

/// `%` and `|` escaped, so that a key part never holds the separator.
fn esc(s: &str) -> String {
    s.replace('%', "%25").replace('|', "%7C")
}

impl Board {
    /// Every index key of an item.
    fn index_keys(&self, item: &Item) -> Vec<(&'static str, String)> {
        let c = item.channel.as_str();
        let mut out = vec![];
        for (k, v) in &item.labels {
            out.push((IX_LABEL, self.key(&[c, k, &esc(v), &item.id])));
        }
        for r in &item.refs {
            out.push((IX_REF, self.key(&[c, &esc(&r.kind), &esc(&r.value), &item.id])));
        }
        out.push((IX_AUTHOR, self.key(&[c, &esc(&actor_key(&item.author)), &item.id])));
        out.sort();
        out.dedup();
        out
    }

    /// Bring the indexes from `old` (None: a new item) to `new`, in the write that stores it.
    pub(crate) fn reindex(&self, ctx: &mut Ctx, old: Option<&Item>, new: &StoredItem) -> Result<()> {
        self.ensure_indexed(ctx)?;
        let before = old.map(|o| self.index_keys(o)).unwrap_or_default();
        let after = self.index_keys(&new.item);
        for k in before.iter().filter(|k| !after.contains(k)) {
            ctx.delete(k.0, &k.1)?;
        }
        let entry = IxEntry { eseq: new.posted_seq, thread: new.item.thread.clone() };
        for k in after.iter().filter(|k| !before.contains(k)) {
            ctx.put(k.0, &k.1, &entry)?;
        }
        Ok(())
    }

    /// Whether the board's indexes are complete.
    pub(crate) fn indexed(&self, rd: &mut dyn Rd) -> Result<bool> {
        Ok(rd.get_raw(IX_MARK, self.scope())?.is_some())
    }

    /// On a board written before the indexes existed: index the next [`BACKFILL_ITEMS`] of its items, and set the
    /// marker once every item is.
    fn ensure_indexed(&self, ctx: &mut Ctx) -> Result<()> {
        if self.indexed(ctx)? {
            return Ok(());
        }
        let at: Option<String> = get_json(ctx, IX_AT, self.scope())?;
        let page = ctx.scan_raw(ITEM, &self.prefix(&[]), at.as_deref(), BACKFILL_ITEMS)?;
        for (_, v) in &page {
            let s: StoredItem = decode(ITEM, v)?;
            let entry = IxEntry { eseq: s.posted_seq, thread: s.item.thread.clone() };
            for (t, k) in self.index_keys(&s.item) {
                ctx.put(t, &k, &entry)?;
            }
        }
        match page.last() {
            Some((last, _)) if page.len() == BACKFILL_ITEMS => ctx.put(IX_AT, self.scope(), last),
            _ => {
                ctx.delete(IX_AT, self.scope())?;
                ctx.put(IX_MARK, self.scope(), &true)
            }
        }
    }

    /// The items of `channel` an index offers for `f`, by event position: None when no index applies (the filter has
    /// no label, ref or author, or the indexes are not complete yet). A superset: check each against the filter.
    pub(crate) fn candidates(&self, rd: &mut dyn Rd, channel: &str, f: &ItemFilter) -> Result<Option<Vec<Candidate>>> {
        // The narrowest prefixes first: a label or ref with its value, the authors, a label key or ref kind.
        let prefixes: Vec<(&str, String)> = if let Some((k, v)) = f.labels.iter().find_map(|l| l.split_once('=')) {
            vec![(IX_LABEL, self.prefix(&[channel, k, &esc(v)]))]
        } else if let Some((k, v)) = f.refs.iter().find_map(|r| r.split_once(':')) {
            vec![(IX_REF, self.prefix(&[channel, &esc(k), &esc(v)]))]
        } else if !f.authors.is_empty() {
            f.authors.iter().map(|a| (IX_AUTHOR, self.prefix(&[channel, &esc(&actor_key(a))]))).collect()
        } else if let Some(k) = f.labels.first() {
            vec![(IX_LABEL, self.prefix(&[channel, k]))]
        } else if let Some(k) = f.refs.first() {
            vec![(IX_REF, self.prefix(&[channel, &esc(k)]))]
        } else {
            return Ok(None);
        };
        if !self.indexed(rd)? {
            return Ok(None);
        }
        let mut out: Vec<Candidate> = vec![];
        for (table, prefix) in prefixes {
            for (k, e) in scan_json::<IxEntry>(rd, table, &prefix)? {
                let id = k.rsplit('|').next().unwrap_or_default().to_string();
                out.push(Candidate { id, eseq: e.eseq, thread: e.thread });
            }
        }
        out.sort_by_key(|c| c.eseq);
        out.dedup_by(|a, b| a.id == b.id);
        Ok(Some(out))
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Outcome;
    use crate::{BoardConfig, Caller, Post, ReadRequest, ThreadsRequest, WriteOptions};
    use mascc_kernel::StoreConfig;

    /// A board written before the indexes existed: its filters read the channel until its next write indexes it.
    #[test]
    fn a_board_without_indexes_is_indexed_by_its_next_write() {
        let b = Board::open_memory(BoardConfig::local(), StoreConfig::default()).unwrap();
        let ada = Caller::person("ada");
        let post = |text: &str, epic: &str| {
            let mut p = Post::new("dev", text);
            p.labels = [("epic".to_string(), epic.to_string())].into();
            b.post(&ada, &p, &WriteOptions::default()).unwrap().0.item
        };
        let one = post("one", "board");
        post("two", "keys");
        // Forget the indexes, as a board of an earlier build has none.
        b.write(&ada, None, |ctx| {
            for t in [IX_LABEL, IX_REF, IX_AUTHOR] {
                for (k, _) in scan_json::<serde_json::Value>(ctx, t, &b.prefix(&[]))? {
                    ctx.delete(t, &k)?;
                }
            }
            ctx.delete(IX_MARK, b.scope())?;
            Ok(Outcome::Changed(()))
        })
        .unwrap();
        let f = || ItemFilter::default().label("epic=board");
        let ids = || b.read(&ada, &ReadRequest::channel("dev").filter(f())).unwrap().items.into_iter().map(|i| i.id).collect::<Vec<_>>();
        let (unindexed, _) = b.snapshot(|rd| b.indexed(rd)).unwrap();
        assert!(!unindexed);
        assert_eq!(ids(), vec![one.id.clone()], "read from the channel");
        assert_eq!(b.threads_page(&ada, &ThreadsRequest::new("dev").filter(f())).unwrap().threads.len(), 1);
        let three = post("three", "board");
        let (indexed, _) = b.snapshot(|rd| b.indexed(rd)).unwrap();
        assert!(indexed);
        let (cands, _) = b.snapshot(|rd| b.candidates(rd, "dev", &f())).unwrap();
        assert_eq!(cands.unwrap().into_iter().map(|c| c.id).collect::<Vec<_>>(), vec![one.id.clone(), three.id.clone()], "the old item is indexed");
        assert_eq!(ids(), vec![one.id, three.id]);
    }

    /// A board larger than one step is indexed over several writes, [`BACKFILL_ITEMS`] items each; the items written
    /// meanwhile (behind the cursor or ahead of it) are indexed by their own writes, and the filters stay right.
    #[test]
    fn a_large_board_is_indexed_in_steps() {
        let b = Board::open_memory(BoardConfig::local(), StoreConfig::default()).unwrap();
        let ada = Caller::person("ada");
        let post = |i: usize| {
            let mut p = Post::new("dev", format!("item {i}"));
            p.labels = [("epic".to_string(), if i.is_multiple_of(10) { "board" } else { "other" }.to_string())].into();
            b.post(&ada, &p, &WriteOptions::default()).unwrap().0.item
        };
        let n = BACKFILL_ITEMS * 2 + 10;
        let mut want: Vec<String> = (0..n).map(post).filter(|i| i.labels["epic"] == "board").map(|i| i.id).collect();
        b.write(&ada, None, |ctx| {
            for t in [IX_LABEL, IX_REF, IX_AUTHOR] {
                for (k, _) in scan_json::<serde_json::Value>(ctx, t, &b.prefix(&[]))? {
                    ctx.delete(t, &k)?;
                }
            }
            ctx.delete(IX_MARK, b.scope())?;
            Ok(Outcome::Changed(()))
        })
        .unwrap();
        let f = || ItemFilter::default().label("epic=board");
        let ids = || b.read(&ada, &ReadRequest::channel("dev").filter(f()).limit(1000)).unwrap().items.into_iter().map(|i| i.id).collect::<Vec<_>>();
        let index_records = || b.snapshot(|rd| Ok(scan_json::<serde_json::Value>(rd, IX_LABEL, &b.prefix(&[]))?.len())).unwrap().0;
        let indexed = || b.snapshot(|rd| b.indexed(rd)).unwrap().0;
        // Three writes: two full steps, and the last (the rest, then the marker).
        for step in 1..=3 {
            want.push(post(n + step * 10).id);
            assert_eq!(indexed(), step == 3, "after write {step}");
            if step < 3 {
                assert!(index_records() <= step * BACKFILL_ITEMS + step, "one step a write: {} after write {step}", index_records());
            }
            assert_eq!(ids(), want, "after write {step}");
        }
        assert_eq!(index_records(), n + 3, "every item, once");
        let (cands, _) = b.snapshot(|rd| b.candidates(rd, "dev", &f())).unwrap();
        assert_eq!(cands.unwrap().into_iter().map(|c| c.id).collect::<Vec<_>>(), want);
        let (at, _) = b.snapshot(|rd| get_json::<String>(rd, IX_AT, b.scope())).unwrap();
        assert_eq!(at, None, "the cursor goes with the backfill");
    }
}
