//! mascc abort: end this workspace's open transaction (or, with --txn, one by id) without
//! landing it: aborted, its write locks released, its task's reservation released (unless --redo), and the agents
//! that read its unlanded work warned (mascc_stig_store::lease::reader_notices).

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{cwd, locate, require_enabled};
use crate::format::plural;
use mascc_stig_check::land::abort_txn;
use mascc_stig_core::json::pretty;
use mascc_stig_store::Store;
use serde_json::json;

const USAGE: &str = include_str!("../../help/abort.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [string("txn"), string("task"), string("repo"), string("reason"), flag("release"), flag("redo"), flag("json")];
    let p = match parse_cli("abort", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    if p.flag("redo") && p.flag("release") {
        eprint!("mascc abort: --redo and --release don't go together\n\n{USAGE}");
        return Ok(2);
    }
    if p.str("txn").is_some() && p.str("task").is_some() {
        eprint!("mascc abort: --txn and --task don't go together\n\n{USAGE}");
        return Ok(2);
    }
    // A clone joined to a coordinator on another machine (or a sandbox): the coordinator aborts its open work.
    if let Some(j) = mascc_stig_git::clone::joined::joined_at(&cwd()).filter(|_| p.str("task").is_none()) {
        return Ok(remote_abort(&p, &j));
    }
    if let Some(task) = p.str("task") {
        let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(2) };
        return abort_task(&p, &ctx, &db, task);
    }
    if p.str("repo").is_some() {
        eprint!("mascc abort: --repo goes with --task\n\n{USAGE}");
        return Ok(2);
    }
    let Some((ctx, db)) = require_enabled()? else { return Ok(2) };
    let here = locate(&cwd(), &ctx.workspaces).map(|(w, _)| w.to_string_lossy().into_owned()).unwrap_or_else(|| ctx.cwd());
    let txn = match p.str("txn") {
        Some(arg) => match crate::format::js_to_number(arg).filter(|n| n.fract() == 0.0 && n.is_finite()) {
            Some(n) => db.get_txn(n as i64)?,
            None => None,
        },
        None => db.list_txns(Some("open"), Some(&mascc_stig_git::kinds::id_at(here.as_str())))?.pop(),
    };
    let Some(txn) = txn.filter(|t| t.status == "open") else {
        let which = match p.str("txn") {
            Some(arg) => format!(" with id {arg}"),
            None => " in this workspace".into(),
        };
        eprintln!("mascc abort: no open work{which}");
        // The contract: 2, as `prepare` (spec/gaps.md "CLI exit codes").
        return Ok(2);
    };
    let closed = abort_txn(&db, &ctx, &txn, p.str("reason"), p.flag("redo")).map_err(|e| crate::Error::Msg(e.to_string()))?;
    if p.flag("json") {
        let v = json!({ "txnId": closed.id, "aborted": true, "reservationReleased": closed.released, "readersWarned": closed.readers, "warnings": closed.queued });
        out(&format!("{}\n", pretty(&v)));
    } else {
        let mut parts = vec![format!("txn #{} aborted", closed.id), "write locks released".to_string()];
        if closed.released {
            parts.push("reservation released".into());
        } else if p.flag("redo") {
            parts.push("reservation kept for the redo".into());
        }
        if !closed.readers.is_empty() {
            parts.push(format!(
                "warned the agents of {} that read its unlanded changes ({})",
                plural(closed.readers.len() as i64, "work"),
                closed.readers.iter().map(|id| format!("txn #{id}")).collect::<Vec<_>>().join(", ")
            ));
        }
        out(&format!("{}\n", parts.join("; ")));
    }
    Ok(0)
}

/// `mascc abort --task <key>`: the task's open work (wherever its workspace is), and the task's attachment closed.
/// Exit 0 when either was there, 2 when the task has neither.
fn abort_task(p: &crate::args::Parsed, ctx: &mascc_stig_check::RepoContext, db: &mascc_stig_store::SqliteStore, task: &str) -> crate::Result<i32> {
    let now = mascc_stig_core::clock::now_ms();
    let txn = mascc_stig_check::attached::open_work_of_task(db, task).map_err(|e| crate::Error::Msg(e.to_string()))?;
    // A work another host continues now (or none does): that host aborts it.
    if let Some(t) = &txn {
        if let Err(e) = mascc_stig_check::attached::ensure_continued_here(db, task, t, "aborts it, and this host learns it from its log") {
            eprintln!("mascc abort: {e}");
            return Ok(2);
        }
    }
    let attachment = mascc_stig_check::attached::attachment_of_task(ctx, task);
    if txn.is_none() && attachment.is_none() {
        eprintln!("mascc abort: no open work for task {task}");
        return Ok(2);
    }
    let closed = match &txn {
        Some(t) => Some(abort_txn(db, ctx, t, p.str("reason"), p.flag("redo")).map_err(|e| crate::Error::Msg(e.to_string()))?),
        None => None,
    };
    // The task's attachment closes (a workspace of another kind stays: only its work ended).
    let detached = match &attachment {
        Some(a) => mascc_stig_check::attached::detach(db, ctx, &a.id, now).map_err(|e| crate::Error::Msg(e.to_string()))?,
        None => false,
    };
    if p.flag("json") {
        let v = match &closed {
            Some(c) => json!({ "task": task, "txnId": c.id, "aborted": true, "reservationReleased": c.released, "readersWarned": c.readers, "warnings": c.queued, "detached": detached }),
            None => json!({ "task": task, "txnId": null, "aborted": false, "reservationReleased": false, "readersWarned": [], "warnings": 0, "detached": detached }),
        };
        out(&format!("{}\n", pretty(&v)));
    } else {
        match &closed {
            Some(c) => out(&format!("task {task}: txn #{} aborted{}\n", c.id, if detached { "; its attachment closed" } else { "" })),
            None => out(&format!("task {task}: no open work; its attachment closed\n")),
        }
    }
    Ok(0)
}

/// `mascc abort` in a clone whose coordinator is on another machine: publish and send its events, then `Abort` its open
/// work there. Exit 2 with `--txn` (it aborts its own work) or when it has no open work; 1 when the coordinator could
/// not be reached.
fn remote_abort(p: &crate::args::Parsed, j: &mascc_stig_git::clone::joined::Joined) -> i32 {
    use mascc_stig_sdk::Backend;
    if p.str("txn").is_some() {
        eprintln!("mascc abort: in a clone joined to a coordinator on another machine, abort its own work (no --txn)");
        return 2;
    }
    let client = match super::land::remote_client(j, "abort") {
        Ok(c) => c,
        Err(code) => return code,
    };
    let h = mascc_stig_sdk::TxnHandle::new(j.workspace.id.clone(), "mascc-abort".into(), None, None);
    let o = mascc_stig_sdk::AbortOptions { reason: p.str("reason").map(str::to_string), redo: p.flag("redo") };
    let r = client.abort(&h, &o);
    let _ = client.close();
    match r {
        Ok(r) => {
            if p.flag("json") {
                out(&format!("{}\n", pretty(&json!({ "txnId": r.id, "aborted": true, "reservationReleased": r.released, "readersWarned": r.readers_warned, "warnings": r.readers_warned.len() }))));
            } else {
                out(&format!("txn #{} aborted; write locks released{}\n", r.id, if r.released { "; reservation released" } else { "" }));
            }
            0
        }
        Err(e) if e.code() == Some(mascc_stig_sdk::ErrorCode::NoTransaction) => {
            eprintln!("mascc abort: no open work in this workspace");
            2
        }
        Err(e) => {
            eprintln!("mascc abort: {e}");
            1
        }
    }
}
