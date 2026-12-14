//! What one user's agents may see of another user's work (`warn.other_users`, spec/policy.md; spec/grpc.md
//! "Identity"). The coordinator enforces it where it hands content out: the warnings of a delivery (to a hook on its
//! machine, to a clone's news, to an SDK client), the uncommitted read (`Read`, `mascc diff --uncommitted`), and
//! `check --live`. The landing check is never restricted: it sees every work.
//!
//! The setting is read from the repository's policy files on the coordinator (its main checkout's committed policy
//! and the local one), never from a connection's policy: a reader can't lift it for itself.
//!
//! Who a user is: a workspace's recorded user (the token's that registered it), else the coordinator's own user
//! (every workspace of its machine). Only another user's **open** work is private: what landed is on the target,
//! which everyone has.

use mascc_stig_check::RepoContext;
use mascc_stig_core::types::Finding;
use mascc_stig_core::NotificationRow;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

use crate::peek::UncommittedRead;

/// What a user's agents see of another user's open work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sight {
    /// Everything, as of their own other agents' work (the default).
    All,
    /// The files and the functions, never a line of code.
    Names,
    /// Nothing.
    Nothing,
}

impl Sight {
    pub fn of(value: &str) -> Sight {
        match value {
            "names" => Sight::Names,
            "none" => Sight::Nothing,
            _ => Sight::All,
        }
    }
}

/// Does any workspace belong to a user other than the coordinator's own (one registered over TCP)? Without one,
/// nothing is private and the policy is not read: a hook on one machine pays one small query.
fn several_users(db: &SqliteStore) -> StoreResult<bool> {
    Ok(db.one::<i64>("SELECT 1 FROM workspace WHERE user IS NOT NULL LIMIT 1", [])?.is_some())
}

/// The setting for a store: [`sight`], or `All` when every workspace is the coordinator's own user's.
fn sight_in(db: &SqliteStore, ctx: &RepoContext) -> StoreResult<Sight> {
    Ok(if several_users(db)? { sight(ctx) } else { Sight::All })
}

/// The repository's setting (its policy files on the coordinator).
pub fn sight(ctx: &RepoContext) -> Sight {
    match mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir) {
        Ok(p) => Sight::of(p.warn.other_users),
        Err(_) => Sight::All,
    }
}

/// The user who owns a workspace: its recorded user, else the coordinator's own.
pub fn user_of_workspace(db: &SqliteStore, workspace_id: &str) -> StoreResult<String> {
    Ok(db.workspace_user(workspace_id)?.unwrap_or_else(mascc_stig_core::workspace::this_user))
}

/// The user of an open transaction (None: it is not open, or not known).
fn user_of_open_txn(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<String>> {
    match db.get_txn(txn_id)?.filter(|t| t.status == "open") {
        Some(t) => Ok(Some(user_of_workspace(db, &t.workspace.id)?)),
        None => Ok(None),
    }
}

/// Is `txn_id` open work of a user other than `reader`?
pub fn private_to_another(db: &SqliteStore, txn_id: Option<i64>, reader: &str) -> StoreResult<bool> {
    let Some(t) = txn_id else { return Ok(false) };
    Ok(user_of_open_txn(db, t)?.is_some_and(|u| u != reader))
}

fn code_spans() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // `a` → `b`, or `a`, with the colon that introduces it.
    RE.get_or_init(|| Regex::new(r":?\s*`[^`\n]*`(\s*→\s*`[^`\n]*`)?").expect("a valid regex"))
}

/// The note that ends a warning whose code was left out.
pub const NAMES_ONLY: &str = "Their code is not shown (the repository's policy: warn.other_users is names).";

/// A warning's text without its code: its first line, without the code it quotes, and a note that says so.
pub fn names_only(message: &str) -> String {
    let first = message.split('\n').next().unwrap_or("");
    let bare = code_spans().replace_all(first, "");
    let bare = bare.split_whitespace().collect::<Vec<_>>().join(" ").replace(" .", ".").replace(" ,", ",").replace(" ;", ";");
    format!("{bare} {NAMES_ONLY}")
}

/// The `detail_json` of a warning without the code it showed (`shown`): a delivery of it is no peek of their code.
fn without_shown(detail: Option<&str>) -> Option<String> {
    let d = detail?;
    match serde_json::from_str::<Value>(d) {
        Ok(Value::Object(mut o)) => {
            o.remove("shown");
            o.remove("diff");
            o.remove("hunks");
            Some(Value::Object(o).to_string())
        }
        _ => Some(d.to_string()),
    }
}

/// Before a delivery to the session `root` of the workspace `reader_ws`: with `none`, the warnings about another user's
/// open work are left out for good (marked delivered at `now`, superseded "private", inside the caller's store
/// transaction), so that they never take a delivery's room.
pub fn suppress(db: &SqliteStore, ctx: &RepoContext, reader_ws: &str, root: &str, now: i64) -> StoreResult<()> {
    if sight_in(db, ctx)? != Sight::Nothing {
        return Ok(());
    }
    let reader = user_of_workspace(db, reader_ws)?;
    let mut hidden = Vec::new();
    for n in db.pending_notifications(root, 10_000, false)? {
        if private_to_another(db, n.source_txn, &reader)? {
            hidden.push(n.id);
        }
    }
    let mut st = db.conn().prepare_cached(
        "UPDATE notification SET delivered_at = ?, detail_json = json_set(COALESCE(detail_json, '{}'), '$.superseded', 'private') WHERE id = ? AND delivered_at IS NULL",
    )?;
    for id in hidden {
        st.execute(mascc_stig_store::rusqlite::params![now, id])?;
    }
    Ok(())
}

/// The warnings of a delivery to the workspace `reader_ws`, as its user may see them: with `names`, those about
/// another user's open work lose their code (text and the code they showed); with `none`, they are left out.
pub fn screen(db: &SqliteStore, ctx: &RepoContext, reader_ws: &str, notes: Vec<NotificationRow>) -> StoreResult<Vec<NotificationRow>> {
    let sight = sight_in(db, ctx)?;
    if sight == Sight::All {
        return Ok(notes);
    }
    let reader = user_of_workspace(db, reader_ws)?;
    let mut out = Vec::with_capacity(notes.len());
    for mut n in notes {
        if !private_to_another(db, n.source_txn, &reader)? {
            out.push(n);
            continue;
        }
        if sight == Sight::Names {
            n.message = names_only(&n.message);
            n.detail_json = without_shown(n.detail_json.as_deref());
            out.push(n);
        }
    }
    Ok(out)
}

/// The user of the workspace `reader_ws` when its agents may see nothing of another user's open work
/// (`warn.other_users: none`), for a note that names works ([`crate::arrival`]): such a work is left out, as
/// [`screen`] leaves out its warnings. None: every work may be named (`all`, or `names`: a note names files only).
pub fn sees_nothing_of_others(db: &SqliteStore, ctx: &RepoContext, reader_ws: &str) -> StoreResult<Option<String>> {
    Ok(match sight_in(db, ctx)? {
        Sight::Nothing => Some(user_of_workspace(db, reader_ws)?),
        _ => None,
    })
}

/// An uncommitted read by the workspace `reader_ws`, as its user may see it: another user's open work keeps its
/// name and the file (and symbol), not its text (`names`), or is not listed (`none`).
pub fn screen_read(db: &SqliteStore, ctx: &RepoContext, reader_ws: &str, r: &mut UncommittedRead) -> StoreResult<()> {
    let sight = sight_in(db, ctx)?;
    if sight == Sight::All {
        return Ok(());
    }
    let reader = user_of_workspace(db, reader_ws)?;
    let mut kept = Vec::with_capacity(r.peers.len());
    for mut p in std::mem::take(&mut r.peers) {
        if !private_to_another(db, p.work.txn_id, &reader)? {
            kept.push(p);
            continue;
        }
        if sight == Sight::Names {
            p.text = None;
            p.file_text = None;
            p.lines = None;
            p.renamed_from = None;
            p.version = None;
            p.private = true;
            kept.push(p);
        }
    }
    r.peers = kept;
    // A copy equal to the integration branch shows no code; one the reader may not know of at all is left out.
    let mut equal = Vec::with_capacity(r.equal.len());
    for mut p in std::mem::take(&mut r.equal) {
        if private_to_another(db, p.work.txn_id, &reader)? {
            if sight != Sight::Names {
                continue;
            }
            p.private = true;
        }
        equal.push(p);
    }
    r.equal = equal;
    Ok(())
}

/// Findings shown to `reader` (`check --live`, `Validate` with `live`): those about another user's open work lose
/// their code (`names`: the message's quoted code, the diff, the callers' lines) or are left out (`none`).
pub fn screen_findings(db: &SqliteStore, ctx: &RepoContext, reader: &str, findings: Vec<Finding>) -> StoreResult<Vec<Finding>> {
    let sight = sight_in(db, ctx)?;
    if sight == Sight::All {
        return Ok(findings);
    }
    let mut out = Vec::with_capacity(findings.len());
    for mut f in findings {
        if !private_to_another(db, f.other.as_ref().and_then(|o| o.txn_id), reader)? {
            out.push(f);
            continue;
        }
        if sight == Sight::Names {
            f.message = names_only(&f.message);
            f.diff = None;
            if let Some(cs) = f.callers.as_mut() {
                for c in cs {
                    c.text = String::new();
                }
            }
            out.push(f);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_only_keeps_the_names_and_drops_the_code() {
        let m = "pkg/geo.py: agent bob (workspace b, branch b) changed the signature of area (added a parameter: unit): `def area(w, h)` → `def area(w, h, unit)` and what it returns: `return w * h` → `return w * h * unit` in their uncommitted work. You call area in pkg/report.py lines 5–9; account for their change before integrating.\n  Now: `def area(w, h, unit)`\n  Diff:\n    -def area(w, h):\n  See their current code: `mascc diff --uncommitted area`";
        let n = names_only(m);
        assert_eq!(
            n,
            format!("pkg/geo.py: agent bob (workspace b, branch b) changed the signature of area (added a parameter: unit) and what it returns in their uncommitted work. You call area in pkg/report.py lines 5–9; account for their change before integrating. {NAMES_ONLY}")
        );
        assert!(!n.contains('`') && !n.contains('\n'));
    }

    #[test]
    fn the_setting_reads_as_it_is_written() {
        assert_eq!(Sight::of("all"), Sight::All);
        assert_eq!(Sight::of("names"), Sight::Names);
        assert_eq!(Sight::of("none"), Sight::Nothing);
    }

    #[test]
    fn a_shown_code_is_removed_from_the_detail() {
        assert_eq!(without_shown(Some(r#"{"a":1,"shown":{"x":2}}"#)).as_deref(), Some(r#"{"a":1}"#));
        assert_eq!(without_shown(None), None);
    }
}
