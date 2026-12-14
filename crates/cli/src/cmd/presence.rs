//! `mascc status --task <key>` and `mascc status --all`: who works where, as data for a host or an operator
//! (spec/cli.md `status`, spec/schemas/presence.json). One work: its state, labels, the files it read and wrote, its
//! last activity, its attachment and the warnings queued for it. Every open work: the same, for each.

use super::out;
use crate::context::RepoContext;
use mascc_stig_core::json::pretty;
use mascc_stig_core::workspace::{this_machine, ATTACHED};
use mascc_stig_core::TxnRow;
use mascc_stig_git::attached as kind;
use mascc_stig_store::{FromRow, SqliteStore, Store};
use serde_json::{json, Map, Value};

/// `status --task <key>` (`task`) or `status --all` (None), in the repository of `--repo`, else `MASCC_REPO`, else the
/// current directory's.
pub fn run(task: Option<&str>, repo: Option<&str>, json_out: bool) -> crate::Result<i32> {
    let Some((ctx, db)) = crate::context::require_enabled_for_host(repo)? else { return Ok(1) };
    match task {
        Some(key) => {
            let work = work_of_task(&ctx, &db, key)?;
            if json_out {
                out(&format!("{}\n", pretty(&json!({ "task": key, "work": work }))));
            } else {
                out(&match &work {
                    Some(w) => line(w),
                    None => format!("task {key}: no work recorded, not attached\n"),
                });
            }
        }
        None => {
            let works = open_works(&ctx, &db)?;
            if json_out {
                out(&format!("{}\n", pretty(&json!({ "works": works }))));
            } else if works.is_empty() {
                out("No open work.\n");
            } else {
                out(&works.iter().map(line).collect::<String>());
            }
        }
    }
    Ok(0)
}

/// The task's work: its open work (its attached workspace's, else the newest open one of the task), else its newest
/// work of any state; else its attachment alone. None: neither.
fn work_of_task(ctx: &RepoContext, db: &SqliteStore, key: &str) -> crate::Result<Option<Value>> {
    let txn = txn_of_task(db, key)?;
    let attachment = mascc_stig_check::attached::attachment_of_task(ctx, key);
    match txn {
        Some(t) => Ok(Some(describe(ctx, db, &t)?)),
        None => match attachment {
            Some(a) => Ok(Some(attached_only(db, &a)?)),
            None => Ok(None),
        },
    }
}

/// The task's work: its open work (its attached workspace's, else the newest open one of the task), else its newest
/// work of any state. None: no work of the task.
pub fn txn_of_task(db: &SqliteStore, key: &str) -> crate::Result<Option<TxnRow>> {
    if let Some(t) = mascc_stig_check::attached::open_work_of_task(db, key).map_err(|e| crate::Error::Msg(e.to_string()))? {
        return Ok(Some(t));
    }
    let id = kind::id_for(this_machine(), key);
    let mut st = db.conn().prepare("SELECT * FROM txn_workspace WHERE task_key = ? OR workspace_id = ? ORDER BY id DESC LIMIT 1")?;
    let mut rows = st.query_map(mascc_stig_store::rusqlite::params![key, id], TxnRow::from_row)?;
    Ok(rows.next().transpose()?)
}

/// Every open work of the repository, oldest first, and each attachment with no open work (nothing recorded yet).
fn open_works(ctx: &RepoContext, db: &SqliteStore) -> crate::Result<Vec<Value>> {
    let mut txns = db.list_txns(Some("open"), None)?;
    txns.sort_by_key(|t| t.id);
    let mut out = Vec::with_capacity(txns.len());
    let mut seen = std::collections::HashSet::new();
    for t in &txns {
        seen.insert(t.workspace.id.clone());
        out.push(describe(ctx, db, t)?);
    }
    let mut lone: Vec<kind::Attachment> = kind::list(&ctx.data_dir).into_iter().filter(|a| !seen.contains(&a.id)).collect();
    lone.sort_by(|a, b| a.attached_at.cmp(&b.attached_at).then(a.id.cmp(&b.id)));
    for a in &lone {
        out.push(attached_only(db, a)?);
    }
    Ok(out)
}

/// A work's state for a host: open, prepared, landed or abandoned.
fn state(db: &SqliteStore, t: &TxnRow) -> crate::Result<&'static str> {
    Ok(match t.status.as_str() {
        "committed" => "landed",
        "aborted" => "abandoned",
        _ if mascc_stig_store::lease::prepared_state(db, t.id)?.is_some() => "prepared",
        _ => "open",
    })
}

/// One work (spec/schemas/presence.json `#/$defs/work`).
fn describe(ctx: &RepoContext, db: &SqliteStore, t: &TxnRow) -> crate::Result<Value> {
    let labels = mascc_stig_live::host::attached_labels(db, &t.workspace.id)?;
    let s = |k: &str| labels.get(k).and_then(Value::as_str).map(str::to_string);
    let agent = s("agent").or(mascc_stig_live::host::sessions_label(db, t.id)?);
    let mut read = std::collections::BTreeSet::new();
    let mut written = std::collections::BTreeSet::new();
    {
        let mut st = db.conn().prepare(
            "SELECT DISTINCT r.path, a.mode FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id
              WHERE c.txn_id = ? AND r.kind = 'file' AND r.scope = 'repo'",
        )?;
        let rows = st.query_map([t.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (path, mode) = row?;
            if mode == "write" {
                written.insert(path);
            } else if mode == "read" {
                read.insert(path);
            }
        }
    }
    let last: Option<i64> = db.one::<Option<i64>>("SELECT MAX(COALESCE(ts_post, ts_pre)) FROM call WHERE txn_id = ?", [t.id])?.flatten().or(t.began_at);
    let queued: i64 = db
        .one::<i64>(
            "SELECT COUNT(*) FROM notification WHERE recipient_txn = ? AND delivered_at IS NULL AND severity IN ('high', 'medium', 'low')
               AND (detail_json IS NULL OR json_extract(detail_json, '$.relevant') IS NOT 0)",
            [t.id],
        )?
        .unwrap_or(0);
    let mut o = Map::new();
    o.insert("task".into(), json!(t.task_key));
    o.insert("txn_id".into(), json!(t.id));
    o.insert("state".into(), json!(state(db, t)?));
    o.insert("workspace".into(), json!({ "id": t.workspace.id, "kind": t.workspace.kind }));
    o.insert("agent".into(), json!(agent));
    o.insert("title".into(), json!(s("title")));
    o.insert("for".into(), json!(s("for")));
    o.insert("branch".into(), json!(t.branch.clone().filter(|_| t.workspace.kind != ATTACHED)));
    o.insert("paths_read".into(), json!(read));
    o.insert("paths_written".into(), json!(written));
    o.insert("last_activity".into(), json!(last));
    o.insert("queued_warnings".into(), json!(queued));
    o.insert("attached".into(), attachment_of(ctx, db, t)?);
    // Held by its host (`workspace hold`): why and until when; null when not.
    let paused = match t.status.as_str() {
        "open" => mascc_stig_store::lease::held(db, t.id, mascc_stig_core::clock::now_ms())?.map(|h| h.to_json()),
        _ => None,
    };
    o.insert("paused".into(), json!(paused));
    Ok(Value::Object(o))
}

/// For an attached work: whether a directory is attached (and there), and when it was last attached; null for
/// another kind.
fn attachment_of(ctx: &RepoContext, db: &SqliteStore, t: &TxnRow) -> crate::Result<Value> {
    if t.workspace.kind != ATTACHED {
        return Ok(Value::Null);
    }
    let a = kind::get(&ctx.data_dir, &t.workspace.id);
    // The last attach of the work (its txn events), else of the attachment.
    let event: Option<i64> = db.one::<Option<i64>>("SELECT MAX(ts) FROM txn_event WHERE txn_id = ? AND kind = 'attach'", [t.id])?.flatten();
    let at = match (&a, event) {
        (Some(a), Some(e)) => Some(a.attached_at.max(e)),
        (Some(a), None) => Some(a.attached_at),
        (None, e) => e,
    };
    Ok(attached_json(a.as_ref(), at))
}

fn attached_json(a: Option<&kind::Attachment>, at: Option<i64>) -> Value {
    json!({
        "attached": a.is_some(),
        "dir_present": a.is_some_and(|a| !a.no_dir && std::path::Path::new(&a.root).is_dir()),
        "no_dir": a.is_some_and(|a| a.no_dir),
        "last_attached_at": at,
    })
}

/// An attachment whose task has no work recorded yet (its agent made no call there): state null.
fn attached_only(db: &SqliteStore, a: &kind::Attachment) -> crate::Result<Value> {
    let labels = mascc_stig_live::host::attached_labels(db, &a.id)?;
    let s = |k: &str| labels.get(k).and_then(Value::as_str).map(str::to_string).or_else(|| match k {
        "agent" => a.agent.clone(),
        "title" => a.title.clone(),
        _ => a.for_whom.clone(),
    });
    Ok(json!({
        "task": a.task,
        "txn_id": null,
        "state": null,
        "workspace": { "id": a.id, "kind": ATTACHED },
        "agent": s("agent"),
        "title": s("title"),
        "for": s("for"),
        "branch": null,
        "paths_read": [],
        "paths_written": [],
        "last_activity": null,
        "queued_warnings": 0,
        "attached": attached_json(Some(a), Some(a.attached_at)),
        "paused": null,
    }))
}

/// One line of text for a work: `<task or txn>: <state>, <agent> (<labels>), <n> files read, <m> written, last active
/// <age>[, attached <age>]`.
fn line(w: &Value) -> String {
    let now = mascc_stig_core::clock::now_ms();
    let age = |v: &Value| crate::format::fmt_age(v.as_i64(), now);
    let name = w["task"].as_str().map(str::to_string).or_else(|| w["txn_id"].as_i64().map(|t| format!("txn #{t}"))).unwrap_or_default();
    let state = w["state"].as_str().unwrap_or("attached, nothing recorded yet");
    let mut parts = vec![];
    if let Some(f) = w["for"].as_str() {
        parts.push(format!("for {f}"));
    }
    if let Some(t) = w["title"].as_str() {
        parts.push(format!("\"{t}\""));
    }
    let labels = if parts.is_empty() { String::new() } else { format!(" ({})", parts.join("; ")) };
    let who = format!("{}{labels}", w["agent"].as_str().unwrap_or("no agent named"));
    let n = |k: &str| w[k].as_array().map(Vec::len).unwrap_or(0);
    let mut s = format!("{name}: {state}, {who}, {} files read, {} written, last active {}", n("paths_read"), n("paths_written"), age(&w["last_activity"]));
    if w["paused"].is_object() {
        let p = &w["paused"];
        let why = p["reason"].as_str().map(|r| format!(": {r}")).unwrap_or_default();
        s.push_str(&format!(", paused{why} (held {})", age(&p["since"])));
    }
    if let Some(q) = w["queued_warnings"].as_i64().filter(|q| *q > 0) {
        s.push_str(&format!(", {q} warnings queued"));
    }
    if w["attached"].is_object() {
        let a = &w["attached"];
        if a["attached"].as_bool() == Some(true) {
            s.push_str(&format!(", attached {}{}", age(&a["last_attached_at"]), if a["dir_present"].as_bool() == Some(true) || a["no_dir"].as_bool() == Some(true) { "" } else { " (its directory is gone)" }));
        } else {
            s.push_str(", no directory attached");
        }
    }
    s.push('\n');
    s
}
