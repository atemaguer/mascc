//! Deleting a board (spec/board.md §2.12): every record under the board's scope, its leases and their streams, its
//! idempotency keys and its events, in one write that appends `board.deleted` and leaves a marker of where the old
//! board's log ended, so that the board does not exist again until it is made again (§2.1).

use crate::access::Caller;
use crate::edges::{EDGE, EDGE_IN, EDGE_OUT};
use crate::error::{BoardError, Result};
use crate::filter::{IX_AT, IX_AUTHOR, IX_LABEL, IX_MARK, IX_REF};
use crate::events::types;
use crate::inbox::{CHAIN, DUP, FOLLOW, HELD, INBOX, MENTION, NOTICE, PRESENCE, TREAD, WAKE, WAKELAST, WAKEOPEN, WINDOW};
use crate::store::{get_json, Ctx, Header, Outcome, Rd, CHANNEL, CSEQ, GRANTS, IDEM, ITEM, MADE, SCHEMA, THREAD, TSEQ};
use crate::{Board, MAIN};
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};

/// Where a deleted board's log ended, key `<project>|<board>`: the sequence of its `board.deleted` event. The board
/// exists again once it has an event after it, or is made again.
pub(crate) const GONE: &str = "board.gone";

/// The core's tables whose keys are the board's scope or start with it: with the parts' ([`crate::part::Part::tables`]),
/// everything a delete removes, but the idempotency keys (per project, chosen by the board they were used on) and the
/// kernel's leases (the parts', removed by [`crate::part::Part::board_deleting`]).
///
/// A table added to the board must be added here, or a delete leaves it behind: the test
/// `every_table_is_deleted` reads the crate's sources for `"board.` tables and fails on one that is missing.
pub(crate) const BOARD_TABLES: &[&str] = &[
    ITEM, CHANNEL, CSEQ, THREAD, TSEQ, SCHEMA, GRANTS, MADE, EDGE, EDGE_IN, EDGE_OUT, INBOX, MENTION, WAKE, WAKEOPEN, WAKELAST, WINDOW, NOTICE, DUP,
    CHAIN, HELD, PRESENCE, TREAD, FOLLOW, GONE, IX_LABEL, IX_REF, IX_AUTHOR, IX_MARK, IX_AT,
];

/// The project's tables a delete keeps, with why: metering counts what was done (§9.5), and which actors have written
/// is the project's, shared with its other boards.
#[cfg(test)]
pub(crate) const KEPT_TABLES: &[&str] = &[crate::store::METER, crate::store::ACTOR];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GoneRec {
    seq: u64,
    revision: u64,
}

/// The sequence of the board's last `board.deleted` event (0: never deleted).
pub(crate) fn gone_seq(board: &Board, rd: &mut dyn Rd) -> Result<u64> {
    Ok(get_json::<GoneRec>(rd, GONE, board.scope())?.map(|g| g.seq).unwrap_or(0))
}

/// Whether the board was deleted and not made again since (no `Open` made it, no event after its end).
pub(crate) fn deleted_in(board: &Board, rd: &mut dyn Rd) -> Result<bool> {
    if board.inner.is_main {
        return Ok(false);
    }
    let gone = gone_seq(board, rd)?;
    Ok(gone > 0 && !board.exists_in(rd)?)
}

/// The error of a call on a board that does not exist (§2.1, §2.12).
pub(crate) fn no_board(board: &Board) -> BoardError {
    let a = board.address();
    BoardError::not_found("board", format!("no board {:?} in project {} (deleted, or never made): a caller with manage makes one by opening it", a.board, a.project))
}

impl Board {
    /// Delete the board with everything in it (§2.12): items, channels, edges, the parts' records and leases, inboxes,
    /// grants, schemas, idempotency keys and events, in one write that appends `board.deleted`, then the only event
    /// left of it. Needs `manage` on the board as a whole. Whether there was anything to delete: a board that does
    /// not exist (or a `main` with no event since its last delete) is left as it is, with no revision taken, for a
    /// caller with `manage` on the project's `main` (anyone else gets `not-found` reason `board`).
    ///
    /// An open stream on the board gets the event and ends with `not-found` reason `board`; a write that runs after
    /// the delete on any server of the store fails the same way. The name may be made again at once (§2.1).
    pub fn delete_board(&self, caller: &Caller) -> Result<(bool, Header)> {
        crate::access::check_profile(caller)?;
        let (deleted, h) = self.write_on(caller, None, false, |ctx| {
            if !self.exists_in(ctx)? {
                let main = self.grants_of(ctx, &format!("{}|{MAIN}", self.address().project))?;
                if self.check_with(&main, caller, None, Verb::Manage).is_err() {
                    return Err(no_board(self));
                }
                return Ok(Outcome::Unchanged(false));
            }
            self.check(ctx, caller, None, Verb::Manage)?;
            let last = ctx.txn.last_seq_raw(&self.inner.stream)?;
            if self.inner.is_main && last == gone_seq(self, ctx)? {
                return Ok(Outcome::Unchanged(false));
            }
            self.clear(ctx)?;
            let actor = caller.actor();
            let seq = ctx.emit(types::BOARD_DELETED, Some(&self.address().board), None, None, Some(&actor), serde_json::json!({ "board": self.address().board, "actor": actor }))?;
            let rev = ctx.revision();
            ctx.put(GONE, self.scope(), &GoneRec { seq, revision: rev })?;
            Ok(Outcome::Changed(true))
        })?;
        if deleted {
            self.inner.validators.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        Ok((deleted, h))
    }

    /// Remove every record, lease, idempotency key and event of the board, in the delete's transaction.
    fn clear(&self, ctx: &mut Ctx) -> Result<()> {
        let prefix = self.prefix(&[]);
        crate::part::each(|p| p.board_deleting(ctx))?;
        for table in BOARD_TABLES.iter().copied().chain(crate::part::tables()) {
            ctx.delete(table, self.scope())?;
            for key in keys(ctx, table, &prefix)? {
                ctx.delete(table, &key)?;
            }
        }
        // Idempotency keys are the project's (§4.1); each record names the board it was used on (older ones: the board
        // of their key's own scope, `<project>|<board>|...`).
        let project = self.project_key(&[]) + "|";
        let board = &self.address().board;
        for key in keys(ctx, IDEM, &project)? {
            let Some(v) = ctx.get_raw(IDEM, &key)? else { continue };
            let named: Option<String> = serde_json::from_slice::<serde_json::Value>(&v).ok().and_then(|r| r.get("board").and_then(|b| b.as_str()).map(str::to_string));
            let on = named.unwrap_or_else(|| key[project.len()..].split('|').next().unwrap_or_default().to_string());
            if on == *board {
                ctx.delete(IDEM, &key)?;
            }
        }
        ctx.txn.clear_stream(&self.inner.stream)?;
        Ok(())
    }
}

/// Every key of a table under a prefix, in key order.
fn keys(rd: &mut dyn Rd, table: &str, prefix: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    loop {
        let page = rd.scan_raw(table, prefix, out.last().map(String::as_str), 500)?;
        let n = page.len();
        out.extend(page.into_iter().map(|(k, _)| k));
        if n < 500 {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `board.*` table named in the crate's sources is deleted with the board, or kept on purpose.
    #[test]
    fn every_table_is_deleted() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut named = std::collections::BTreeSet::new();
        let mut dirs = vec![src];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    for line in std::fs::read_to_string(&p).unwrap().lines() {
                        let l = line.trim();
                        if !(l.starts_with("pub(crate) const ") || l.starts_with("const ") || l.starts_with("pub const ")) || !l.contains(": &str = \"board.") {
                            continue;
                        }
                        let t = l.split('"').nth(1).unwrap();
                        named.insert(t.to_string());
                    }
                }
            }
        }
        let known: std::collections::BTreeSet<String> = BOARD_TABLES.iter().chain(KEPT_TABLES).chain(&[IDEM]).copied().chain(crate::part::tables()).map(|s| s.to_string()).collect();
        let missing: Vec<&String> = named.difference(&known).collect();
        assert!(missing.is_empty(), "tables a board delete neither removes nor keeps on purpose (add them to BOARD_TABLES, or a part's tables()): {missing:?}");
        assert!(named.len() >= BOARD_TABLES.len(), "the scan found the tables: {named:?}");
    }
}
