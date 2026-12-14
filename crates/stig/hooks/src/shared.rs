//! Who else is working in a checkout: shared mode, steering, and when work is done.
//!
//! A checkout is in shared mode while more than one top-level session works in it: each is told once that another
//! agent is there. With workspaces.shared "steer", a session that starts in such a checkout gets a workspace of its own
//! instead, and is told to work there. "Working": the session has not ended, was seen in the last OPEN_MS, and is not
//! idle after the end of its turn (its last event is a Stop).
//!
//! SQLite only, except steer, which creates a workspace.

use mascc_stig_git::kinds::id_at;
use crate::context::RepoContext;
use crate::workspace::{create_workspace, slug, NewWorkspace};
use mascc_stig_core::agent::agent_label;
use mascc_stig_core::policy::Policy;
use mascc_stig_core::types::NewNotification;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Value};
use std::path::Path;

pub use mascc_stig_store::shared::{working_sessions, Peer, WorkingOpts, OPEN_MS};

/// The workspace mascc made for a steered session, if any.
pub fn steered_workspace(db: &SqliteStore, session_id: &str) -> StoreResult<Option<String>> {
    db.one(
        "SELECT locator FROM workspace WHERE owner = ? AND origin = 'steered' AND removed_at IS NULL ORDER BY created_at DESC LIMIT 1",
        [session_id],
    )
}

/// The peers that are another party to `session`: a session of the same owner (as its harness named it)
/// is the same person's other chat, sharing the workspace's open work, not another agent in the checkout.
fn other_parties(db: &SqliteStore, session: &str, mut peers: Vec<Peer>) -> StoreResult<Vec<Peer>> {
    let Some(mine) = mascc_stig_store::shared::session_owner(db, session)? else { return Ok(peers) };
    let mut keep = Vec::with_capacity(peers.len());
    for p in peers.drain(..) {
        if mascc_stig_store::shared::session_owner(db, &p.id)?.as_deref() != Some(mine.as_str()) {
            keep.push(p);
        }
    }
    Ok(keep)
}

/// Is `session` only visiting `workspace_root`: it started in another checkout and came here (its shell's `cd`, to
/// read another work's diff) without writing here? A visitor is not another agent
/// working in this checkout, and doesn't work in it itself. A session whose start mascc didn't see, or that started
/// here, is not a visitor.
fn visiting(db: &SqliteStore, session: &str, workspace_root: &str) -> StoreResult<bool> {
    let started_in: Option<String> = db
        .one::<Option<String>>(
            "SELECT json_extract(detail_json, '$.cwd') FROM lifecycle WHERE session_id = ? AND event = 'SessionStart' ORDER BY id LIMIT 1",
            [session],
        )?
        .flatten();
    let here = id_at(workspace_root);
    let elsewhere = started_in.and_then(|cwd| mascc_stig_git::gitinfo::find_repo(&cwd)).is_some_and(|r| id_at(&r.workspace_root.to_string_lossy()) != here);
    if !elsewhere {
        return Ok(false);
    }
    let wrote_here = db
        .one::<i64>(
            "SELECT 1 FROM access a JOIN call c ON c.id = a.call_id JOIN session s ON s.id = c.session_id
              WHERE (s.id = ?1 OR s.parent_id = ?1) AND a.mode = 'write' AND a.workspace_id = ?2 LIMIT 1",
            [session, here.as_str()],
        )?
        .is_some();
    Ok(!wrote_here)
}

/// `peers` without the visitors of `workspace_root` ([`visiting`]).
fn working_here(db: &SqliteStore, workspace_root: &str, peers: Vec<Peer>) -> StoreResult<Vec<Peer>> {
    let mut keep = Vec::with_capacity(peers.len());
    for p in peers {
        if !visiting(db, &p.id, workspace_root)? {
            keep.push(p);
        }
    }
    Ok(keep)
}

/// Was this session already told about another agent in `workspace_root`?
fn told(db: &SqliteStore, session_id: &str, workspace_root: &str) -> StoreResult<bool> {
    let mut st = db.conn().prepare("SELECT detail_json FROM lifecycle WHERE session_id = ? AND event = 'SharedCheckout'")?;
    let rows = st.query_map([session_id], |r| r.get::<_, Option<String>>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows.iter().any(|d| {
        serde_json::from_str::<Value>(d.as_deref().unwrap_or("{}")).ok().and_then(|v| v.get("workspace").and_then(Value::as_str).map(|w| w == workspace_root)).unwrap_or(false)
    }))
}

fn name(p: &Peer) -> String {
    agent_label(p.label.as_deref(), &p.id)
}

fn kind(p: &Peer) -> &str {
    mascc_stig_core::agent::harness_name(&p.agent_kind, p.harness.as_deref())
}

/// The one sentence a session gets when another agent works in its checkout.
pub fn shared_note(peers: &[Peer], workspace_root: &str) -> String {
    let who = if peers.len() == 1 { format!("Another agent ({}, {})", name(&peers[0]), kind(&peers[0])) } else { format!("{} other agents", peers.len()) };
    format!(
        "[mascc] {who} {} working in this same checkout ({workspace_root}), on the same files: re-read a file before you change it, and mascc warns you when you both change the same file.",
        if peers.len() == 1 { "is" } else { "are" }
    )
}

/// The instruction a steered session gets: where its workspace is, and how to work there with absolute paths.
pub fn steer_note(peers: &[Peer], from: &str, dir: &str, branch: &str) -> String {
    let who = if peers.len() == 1 { format!("another agent ({})", name(&peers[0])) } else { format!("{} other agents", peers.len()) };
    [
        format!("[mascc] {who} {} already working in {from}, so mascc made a workspace for you: {dir} (branch {branch}).", if peers.len() == 1 { "is" } else { "are" }),
        format!("Do all of your work there, not in {from}: give Read, Edit and Write absolute paths under {dir}, and start shell commands with `cd {dir} && `."),
        "Commit your work there; mascc lands it when your session ends.".to_string(),
    ]
    .join(" ")
}

fn reminder(db: &SqliteStore, dir: &str) -> StoreResult<String> {
    let branch = db.get_workspace(&id_at(dir))?.and_then(|w| w.branch).unwrap_or_else(|| "?".into());
    Ok(format!(
        "[mascc] Reminder: your workspace is {dir} (branch {branch}). Do all of your work there: absolute paths under it for Read, Edit and Write, and `cd {dir} && ` before shell commands."
    ))
}

/// A steered session's workspace, once, at its first tool call (inside the hook's store transaction).
pub fn steer_reminder(db: &SqliteStore, session_id: &str, dir: &str, now: i64) -> StoreResult<Option<String>> {
    if db.one::<i64>("SELECT 1 FROM lifecycle WHERE session_id = ? AND event = 'SteerReminder'", [session_id])?.is_some() {
        return Ok(None);
    }
    db.insert_lifecycle(Some(session_id), "SteerReminder", now, Some(&json!({ "workspace": dir })))?;
    reminder(db, dir).map(Some)
}

#[derive(Debug, Clone, Default)]
pub struct Arrival {
    /// Text for the new session's first context injection.
    pub text: Option<String>,
    /// 'warn' | 'steer'.
    pub mode: Option<&'static str>,
    /// steer: the workspace made for the session.
    pub steered: Option<String>,
}

/// SessionStart of a top-level session in `workspace_root`: if other sessions work there, enter shared mode (warn) or
/// steer the new session into a workspace of its own. A session steered before is told its workspace again. Outside the
/// hook's store transaction: steer runs git.
pub fn on_arrival(ctx: &RepoContext, db: &SqliteStore, policy: &Policy, session_id: &str, workspace_root: &str, now: i64) -> StoreResult<Arrival> {
    if let Some(earlier) = steered_workspace(db, session_id)? {
        return Ok(Arrival { text: Some(reminder(db, &earlier)?), mode: Some("steer"), steered: Some(earlier) });
    }
    let peers = other_parties(db, session_id, working_sessions(db, &id_at(workspace_root), session_id, now, WorkingOpts { top_level: true, ..Default::default() })?)?;
    let peers = working_here(db, workspace_root, peers)?;
    if peers.is_empty() || told(db, session_id, workspace_root)? {
        return Ok(Arrival::default());
    }
    if policy.workspaces.shared == "steer" {
        let short: String = slug(session_id).chars().take(8).collect();
        let name = format!("session-{short}");
        let o = NewWorkspace { name: Some(&name), session_id: Some(session_id), origin: "steered", now, ..Default::default() };
        // No workspace (no integration branch, a git failure): fall back to shared mode, which always works.
        if let Ok(created) = create_workspace(ctx, Some(db), policy, &o) {
            let ids: Vec<&str> = peers.iter().map(|p| p.id.as_str()).collect();
            db.with_tx(|db| {
                db.insert_lifecycle(
                    Some(session_id),
                    "SharedCheckout",
                    now,
                    Some(&json!({ "workspace": workspace_root, "mode": "steer", "steered": created.path, "branch": created.branch, "peers": ids })),
                )?;
                db.upsert_session(session_id, &[("workspace_id", id_at(&created.path).into()), ("branch", created.branch.clone().into())])
            })?;
            return Ok(Arrival { text: Some(steer_note(&peers, workspace_root, &created.path, &created.branch)), mode: Some("steer"), steered: Some(created.path) });
        }
    }
    let text = db.with_tx(|db| enter_shared(db, session_id, workspace_root, &peers, now))?;
    Ok(Arrival { text: Some(text), mode: Some("warn"), steered: None })
}

/// Before a tool call: tell a session once when another session works in its checkout, if SessionStart didn't. Only
/// sessions seen since this one started count. Inside the hook's store transaction.
pub fn notice_shared(db: &SqliteStore, root_session: &str, workspace_root: &str, started_at: Option<i64>, now: i64) -> StoreResult<Option<String>> {
    let peers = other_parties(db, root_session, working_sessions(db, &id_at(workspace_root), root_session, now, WorkingOpts { top_level: true, active_since: Some(started_at.unwrap_or(now)), ..Default::default() })?)?;
    if peers.is_empty() || told(db, root_session, workspace_root)? || steered_workspace(db, root_session)?.is_some() {
        return Ok(None);
    }
    let peers = working_here(db, workspace_root, peers)?;
    if peers.is_empty() || visiting(db, root_session, workspace_root)? {
        return Ok(None);
    }
    enter_shared(db, root_session, workspace_root, &peers, now).map(Some)
}

/// Record that `session_id` shares `workspace_root` with `peers`, queue a note for each of them, and return its own
/// note. Inside a store transaction.
fn enter_shared(db: &SqliteStore, session_id: &str, workspace_root: &str, peers: &[Peer], now: i64) -> StoreResult<String> {
    let ids: Vec<&str> = peers.iter().map(|p| p.id.as_str()).collect();
    db.insert_lifecycle(Some(session_id), "SharedCheckout", now, Some(&json!({ "workspace": workspace_root, "mode": "warn", "peers": ids })))?;
    let me_label: Option<String> = db.one("SELECT label FROM session WHERE id = ?", [session_id])?.flatten();
    let me_name = agent_label(me_label.as_deref(), session_id);
    let base = Path::new(workspace_root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for p in peers {
        if told(db, &p.id, workspace_root)? {
            continue;
        }
        db.insert_lifecycle(Some(&p.id), "SharedCheckout", now, Some(&json!({ "workspace": workspace_root, "mode": "warn", "peers": [session_id] })))?;
        db.enqueue_notification(&NewNotification {
            recipient_session: p.id.clone(),
            recipient_txn: None,
            source_session: Some(session_id.to_string()),
            source_txn: None,
            source_call: None,
            kind: "isolation_violation".into(),
            severity: "medium".into(),
            path: None,
            message: format!(
                "Another agent ({me_name}) started working in this same checkout ({base}), on the same files: re-read a file before you change it, and mascc warns you when you both change the same file."
            ),
            detail_json: Some(mascc_stig_core::json::stringify(&json!({ "workspace": workspace_root, "shared": true, "violation": "shared_workspace" }))),
            dedupe_key: format!("shared:{workspace_root}:{}:{session_id}", p.id),
            coalesce_key: None,
            created_at: now,
        })?;
    }
    Ok(shared_note(peers, workspace_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, label: Option<&str>, kind: &str) -> Peer {
        Peer { id: id.into(), label: label.map(str::to_string), agent_kind: kind.into(), harness: None, started_at: None, last_seen_at: None }
    }

    #[test]
    fn a_generic_session_is_named_by_its_harness() {
        let mut cursor = peer("s2", Some("Builder"), "generic");
        cursor.harness = Some("Cursor".into());
        assert!(shared_note(&[cursor], "/r").starts_with("[mascc] Another agent (Builder, Cursor) is working"));
    }

    #[test]
    fn notes() {
        assert_eq!(
            shared_note(&[peer("s1", Some("bob"), "codex")], "/r"),
            "[mascc] Another agent (bob, Codex) is working in this same checkout (/r), on the same files: re-read a file before you change it, and mascc warns you when you both change the same file."
        );
        assert!(shared_note(&[peer("a", None, "claude-code"), peer("b", None, "x")], "/r").starts_with("[mascc] 2 other agents are working"));
        assert!(steer_note(&[peer("abcdefghij", None, "codex")], "/r", "/w", "mascc/x").starts_with("[mascc] another agent (agent abcdefgh) is already working in /r, so mascc made a workspace for you: /w (branch mascc/x). Do all"));
    }
}
