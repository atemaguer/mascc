//! mascc prepare: two-phase commit's prepare. Validate the work now (as `mascc check`); only
//! if no finding blocks it, record it as prepared, with the integration-branch tip it was validated against.

use super::land::{big_stack, broken_exit};
use super::out;
use crate::args::{flag, parse_cli, string, Cli, Parsed};
use crate::context::{cwd, locate, require_enabled};
use crate::format::{plural, workspace_label, Colors};
use mascc_stig_check::check::{land_target, landing_policy, report, sync, TxnReport};
use mascc_stig_check::land::prepare_txn;
use mascc_stig_check::RepoContext;
use mascc_stig_core::diagnostic::{diagnostic_lines, DiagnosticStyle};
use mascc_stig_core::json::pretty;
use mascc_stig_core::Severity;
use mascc_stig_store::{SqliteStore, Store};

const USAGE: &str = include_str!("../../help/prepare.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [string("txn"), string("task"), string("repo"), string("target"), flag("json")];
    let p = match parse_cli("prepare", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    if p.str("txn").is_some() && p.str("task").is_some() {
        eprint!("mascc prepare: --txn and --task don't go together\n\n{USAGE}");
        return Ok(2);
    }
    // A clone joined to a coordinator on another machine (or a sandbox): the coordinator validates and prepares.
    if let Some(j) = mascc_stig_git::clone::joined::joined_at(&cwd()).filter(|_| p.str("task").is_none()) {
        return Ok(remote_prepare(&p, &j));
    }
    if let Some(b) = mascc_stig_hooks::context::broken_here(&cwd()).filter(|_| p.str("task").is_none()) {
        return Ok(broken_exit("prepare", p.flag("json"), b.link.why(), &b.sentence));
    }
    if p.str("repo").is_some() && p.str("task").is_none() {
        eprint!("mascc prepare: --repo goes with --task\n\n{USAGE}");
        return Ok(2);
    }
    big_stack(|| {
        let found = if p.str("task").is_some() { crate::context::require_enabled_for_host(p.str("repo"))? } else { require_enabled()? };
        let Some((ctx, db)) = found else { return Ok(2) };
        match prepare_run(&p, &ctx, &db) {
            Ok(code) => Ok(code),
            Err(mascc_stig_check::Error::Policy(e)) => {
                eprintln!("mascc prepare: {e}");
                Ok(2)
            }
            Err(e) => {
                eprintln!("mascc prepare: internal error: {e}");
                Ok(2)
            }
        }
    })
}

fn no_target() -> mascc_stig_check::Result<i32> {
    eprintln!("mascc prepare: no target branch found (pass --target <branch>)");
    Ok(2)
}

fn prepare_run(p: &Parsed, ctx: &RepoContext, db: &SqliteStore) -> mascc_stig_check::Result<i32> {
    let now = || mascc_stig_core::clock::now_ms();
    let target: String;
    let rep: TxnReport;
    let task = p.str("task");
    if let Some(key) = task {
        // The task's open work, wherever its workspace is (an attached one's directory may be gone by now).
        // Nothing to validate (no open work recorded for the task: its agent never wrote, or its work was closed):
        // nothing blocks.
        let nothing = |txn: Option<i64>, why: &str| {
            if p.flag("json") {
                let target = p.str("target").unwrap_or("");
                out(&format!("{}\n", pretty(&serde_json::json!({ "task": key, "txnId": txn, "prepared": false, "target": target, "base": null, "blocking": [], "findings": [], "warnings": [], "summary": format!("Task {key}: {why}: nothing to validate.") }))));
            } else {
                out(&format!("task {key}: {why}: nothing to validate\n"));
            }
            Ok(0)
        };
        let Some(txn) = mascc_stig_check::attached::open_work_of_task(db, key)? else { return nothing(None, "no open work recorded") };
        let Some(found) = land_target(db, ctx, p.str("target"), txn.locator(), Some(&txn.workspace.id), txn.branch.as_deref())? else { return no_target() };
        target = found;
        landing_policy(ctx, &ctx.cwd(), &target)?;
        sync(db, ctx, &target, now())?;
        let fresh = db.get_txn(txn.id)?.unwrap_or(txn);
        if fresh.status != "open" {
            return nothing(Some(fresh.id), &format!("txn #{} is {}", fresh.id, if fresh.status == "committed" { "landed" } else { fresh.status.as_str() }));
        }
        rep = report(db, ctx, &fresh, &target, false)?;
    } else if let Some(arg) = p.str("txn") {
        let id = crate::format::js_to_number(arg).filter(|n| n.fract() == 0.0 && n.is_finite()).map(|n| n as i64);
        let txn = match id {
            Some(id) => db.get_txn(id)?,
            None => None,
        };
        let Some(txn) = txn.filter(|t| t.status == "open") else {
            eprintln!("mascc prepare: no open work with id {arg}");
            return Ok(2);
        };
        let Some(found) = land_target(db, ctx, p.str("target"), txn.locator(), Some(&txn.workspace.id), txn.branch.as_deref())? else { return no_target() };
        target = found;
        if let Some(b) = mascc_stig_check::workspaces::broken(ctx, &txn.workspace, Some(&target)) {
            return Ok(broken_exit("prepare", p.flag("json"), b.why, &b.sentence));
        }
        landing_policy(ctx, &ctx.cwd(), &target)?; // an invalid policy fails before anything else
        sync(db, ctx, &target, now())?;
        let fresh = db.get_txn(txn.id)?.unwrap_or(txn); // the sync may have closed it
        if fresh.status != "open" {
            eprintln!("mascc prepare: txn #{} is {}", fresh.id, if fresh.status == "committed" { "landed" } else { fresh.status.as_str() });
            return Ok(2);
        }
        rep = report(db, ctx, &fresh, &target, false)?;
    } else {
        let wt = locate(&cwd(), &ctx.workspaces).map(|(w, _)| w.to_string_lossy().into_owned()).unwrap_or_else(|| ctx.cwd());
        let branch = mascc_stig_git::target::branch_at(&wt);
        let Some(found) = land_target(db, ctx, p.str("target"), &wt, Some(&mascc_stig_git::kinds::id_at(&wt)), branch.as_deref())? else { return no_target() };
        target = found;
        if let Some(b) = ctx.workspace_of(std::path::Path::new(&wt)).and_then(|ws| mascc_stig_check::workspaces::broken(ctx, &ws, Some(&target))) {
            return Ok(broken_exit("prepare", p.flag("json"), b.why, &b.sentence));
        }
        landing_policy(ctx, &ctx.cwd(), &target)?;
        sync(db, ctx, &target, now())?;
        let mut open = db.list_txns(Some("open"), Some(&mascc_stig_git::kinds::id_at(wt.as_str())))?;
        if open.is_empty() {
            // No hook opened work here: the workspace's commits are its work, judged from their diff.
            if let Some(ws) = ctx.workspace_of(std::path::Path::new(&wt)) {
                open.extend(mascc_stig_check::workspaces::open_from_diff(db, ctx, &ws, &target, now())?);
            }
        }
        let mut reports = vec![];
        for t in &open {
            reports.push(report(db, ctx, t, &target, false)?);
        }
        let Some(last) = reports.pop() else {
            eprintln!("mascc prepare: no open work in this workspace");
            return Ok(2);
        };
        rep = last;
    }
    let txn = rep.txn.clone();
    let o = prepare_txn(db, ctx, &rep, &target)?;
    if p.flag("json") {
        let mut v = o.to_json();
        if let (Some(k), Some(m)) = (task, v.as_object_mut()) {
            m.insert("task".into(), serde_json::json!(k));
        }
        // The findings as a host's warning objects (spec/schemas/warning.json): the ids and host severities its
        // warnings have.
        let mut warnings = Vec::with_capacity(o.findings.len());
        for f in &o.findings {
            warnings.push(mascc_stig_live::host::of_finding(db, &txn, f)?);
        }
        if let Some(m) = v.as_object_mut() {
            m.insert("warnings".into(), serde_json::Value::Array(warnings));
        }
        out(&format!("{}\n", pretty(&v)));
    } else if task.is_some() {
        out(&compact_summary(&o, txn.id, &target, task.unwrap_or("")));
    } else {
        let c = Colors::auto();
        let at = format!("{target}@{}", o.base.as_deref().map(|b| b.chars().take(7).collect::<String>()).unwrap_or_else(|| "—".into()));
        if !o.blocking.is_empty() {
            out(&format!(
                "{}  {}: {}: {} against {at}\n",
                c.bold(&format!("txn #{}", txn.id)),
                workspace_label(Some(txn.locator()), txn.branch.as_deref()),
                c.red("not prepared"),
                plural(o.blocking.len() as i64, "blocking finding")
            ));
            let sev = |_s: Severity, t: &str| c.red(t);
            let dim = |t: &str| c.dim(t);
            for f in &o.blocking {
                let lines = diagnostic_lines(f, &DiagnosticStyle { severity: Some(&sev), dim: Some(&dim), indent: "  ", target: Some(&target), verbose: false });
                out(&format!("{}\n", lines.join("\n")));
            }
        } else {
            // Prepared: the findings that don't block follow the verdict, as the blocking ones would.
            let below = non_blocking(&o);
            let tail = if below.is_empty() { String::new() } else { c.dim(&format!(" ({}, none blocking)", plural(below.len() as i64, "finding"))) };
            out(&format!("txn #{} prepared: validated against {at}{tail}\n", txn.id));
            let sev = |_s: Severity, t: &str| c.yellow(t);
            let dim = |t: &str| c.dim(t);
            for f in below {
                let lines = diagnostic_lines(f, &DiagnosticStyle { severity: Some(&sev), dim: Some(&dim), indent: "  ", target: Some(&target), verbose: false });
                out(&format!("{}\n", lines.join("\n")));
            }
        }
        if o.uncaptured {
            out(&format!("{}\n", c.dim("  reads: none recorded (no hook saw this work): judged from its diff; stale reads not checked")));
        }
    }
    Ok(if o.blocking.is_empty() { 0 } else { 1 })
}

/// At most this many bytes of `prepare --task`'s text: a host shows the end of a check's output (SuperTag: its last
/// 16 KiB) to the agent that repairs the work, so it stays well under that.
const COMPACT_MAX: usize = 6 * 1024;

/// The findings of a prepared work that don't block it.
fn non_blocking(o: &mascc_stig_check::land::PrepareOutcome) -> Vec<&mascc_stig_core::Finding> {
    o.findings.iter().filter(|f| !o.blocking.contains(f)).collect()
}

/// `prepare --task`'s text: the blocking findings first, most severe first, one line each (its kind, where, the
/// message), with no banner; then one line with the verdict. Prepared: the verdict first, then the findings that don't
/// block, in the same lines. Cut at [`COMPACT_MAX`] bytes with how many more there are. No colours: it is read as text.
fn compact_summary(o: &mascc_stig_check::land::PrepareOutcome, txn: i64, target: &str, task: &str) -> String {
    let at = format!("{target}@{}", o.base.as_deref().map(|b| b.chars().take(7).collect::<String>()).unwrap_or_else(|| "—".into()));
    if o.blocking.is_empty() {
        let below = non_blocking(o);
        let tail = if below.is_empty() { String::new() } else { format!(" ({}, none blocking)", plural(below.len() as i64, "finding")) };
        let verdict = format!("mascc: task {task} (txn #{txn}) is ready to land: validated against {at}{tail}\n");
        let lines = compact_lines(&below, verdict.len(), task);
        return format!("{verdict}{lines}");
    }
    let verdict = format!("mascc: task {task} (txn #{txn}) is not ready to land in {target}: {} against {at}\n", plural(o.blocking.len() as i64, "blocking finding"));
    let mut text = compact_lines(&o.blocking.iter().collect::<Vec<_>>(), verdict.len(), task);
    if o.uncaptured {
        text.push_str("(no reads recorded for this work: judged from its diff; stale reads not checked)\n");
    }
    text.push_str(&verdict);
    text
}

/// The findings, most severe first, one line each (`- [<severity>] <kind> <path:lines>: <message>`), in at most
/// [`COMPACT_MAX`] bytes with `reserved` of them taken: past it, how many more there are.
fn compact_lines(findings: &[&mascc_stig_core::Finding], reserved: usize, task: &str) -> String {
    let mut sorted: Vec<&mascc_stig_core::Finding> = findings.to_vec();
    sorted.sort_by_key(|f| std::cmp::Reverse(f.severity));
    let mut text = String::new();
    for (i, f) in sorted.iter().enumerate() {
        let place = match (&f.path, f.lines) {
            (Some(p), Some((a, b))) if a == b => format!("{p}:{a}"),
            (Some(p), Some((a, b))) => format!("{p}:{a}-{b}"),
            (Some(p), None) => p.clone(),
            _ => String::new(),
        };
        let msg: String = f.message.split_whitespace().collect::<Vec<_>>().join(" ");
        let msg = if msg.chars().count() > 400 { format!("{}…", msg.chars().take(400).collect::<String>()) } else { msg };
        let line = if place.is_empty() || f.path.as_deref().is_some_and(|p| msg.contains(p)) {
            format!("- [{}] {}: {msg}\n", f.severity.as_str(), f.kind)
        } else {
            format!("- [{}] {} {place}: {msg}\n", f.severity.as_str(), f.kind)
        };
        if text.len() + line.len() + reserved > COMPACT_MAX {
            text.push_str(&format!("… and {} more (mascc prepare --task {task} --json lists them all)\n", sorted.len() - i));
            break;
        }
        text.push_str(&line);
    }
    text
}

/// `mascc prepare` in a clone whose coordinator is on another machine: publish and send its events, then `Prepare` its
/// open work there. Exit 0 prepared, 1 blocked, 2 wrong usage or no open work, 1 also when the coordinator could not be
/// reached.
fn remote_prepare(p: &Parsed, j: &mascc_stig_git::clone::joined::Joined) -> i32 {
    use mascc_stig_sdk::Backend;
    if p.str("txn").is_some() {
        eprintln!("mascc prepare: in a clone joined to a coordinator on another machine, prepare its own work (no --txn)");
        return 2;
    }
    let client = match super::land::remote_client(j, "prepare") {
        Ok(c) => c,
        Err(code) => return code,
    };
    let h = mascc_stig_sdk::TxnHandle::new(j.workspace.id.clone(), "mascc-prepare".into(), None, None);
    let r = client.prepare(&h, &mascc_stig_sdk::PrepareOptions { target: p.str("target").map(str::to_string) });
    let _ = client.close();
    match r {
        Ok(r) => {
            if p.flag("json") {
                let v = serde_json::json!({ "txnId": r.id, "prepared": r.prepared, "target": r.target, "base": r.base, "summary": r.summary, "blocking": r.blocking, "findings": r.findings });
                out(&format!("{}\n", pretty(&v)));
            } else {
                out(&format!("txn #{} {} against {}\n", r.id, if r.prepared { "prepared" } else { "not prepared" }, r.target));
                for f in &r.blocking {
                    out(&format!("  [{}] {} [{}]\n", f.severity, f.message, f.kind));
                }
            }
            if r.prepared {
                0
            } else {
                1
            }
        }
        Err(e) if e.code() == Some(mascc_stig_sdk::ErrorCode::NoTransaction) => {
            eprintln!("mascc prepare: no open work in this workspace");
            2
        }
        Err(e) => {
            eprintln!("mascc prepare: {e}");
            1
        }
    }
}
