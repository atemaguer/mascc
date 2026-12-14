//! mascc land: the landing check (the commit gate). Each attempt is the SDK's landing
//! (mascc_stig_check::land::land_txn); this adds --all, --wait and the output.

use super::out;
use crate::args::{flag, parse_cli, string, Cli, Parsed};
use crate::context::{cwd, locate, require_enabled};
use crate::format::{fmt_duration, plural, workspace_label, Colors};
use mascc_stig_check::check::{land_target, landing_policy, sync};
use mascc_stig_check::land::{accumulated_json, land_txn, landable, LandOptions, LandResult};
use mascc_stig_check::RepoContext;
use mascc_stig_core::diagnostic::{diagnostic_lines, DiagnosticStyle};
use mascc_stig_core::json::pretty;
use mascc_stig_core::policy::format_duration;
use mascc_stig_core::{Policy, Severity, TxnRow};
use mascc_stig_store::Store;
use serde_json::json;
use std::collections::HashMap;

const USAGE: &str = include_str!("../../help/land.txt");

/// Every value of a repeatable string option (`--accept a --accept=b`), in order; parse_args keeps only the last.
pub fn all_values(args: &[String], name: &str) -> Vec<String> {
    let long = format!("--{name}");
    let eq = format!("--{name}=");
    let mut out = vec![];
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            break;
        }
        if *a == long {
            if let Some(v) = args.get(i + 1) {
                out.push(v.clone());
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix(&eq) {
            out.push(v.to_string());
        } else if a.starts_with("--") && !a.contains('=') && STRING_OPTS.contains(&&a[2..]) {
            i += 2; // another option's value, which may look like `--accept`
            continue;
        }
        i += 1;
    }
    out
}

const STRING_OPTS: &[&str] = &["target", "txn", "accept", "max-attempts", "poll", "record", "task", "repo"];

/// Run `f` on a thread with a large stack: tree-sitter trees of deeply nested code are walked recursively (a landing
/// must not abort on `f(f(f(…)))` 10,000 deep; only the pages used are committed).
pub fn big_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| std::thread::Builder::new().stack_size(1 << 30).spawn_scoped(s, f).expect("a thread").join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
}

/// `Number(s)` of JavaScript for an option value (NaN when it isn't a number).
fn js_number(s: &str) -> f64 {
    crate::format::js_to_number(s).unwrap_or(f64::NAN)
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("target"),
        flag("all"),
        string("txn"),
        string("accept"),
        flag("force"),
        flag("dry-run"),
        string("max-attempts"),
        flag("wait"),
        string("poll"),
        flag("no-defer"),
        flag("json"),
        string("record"),
        string("task"),
        string("repo"),
    ];
    let p = match parse_cli("land", args, &opts, USAGE, false) {
        // The contract: 2 for wrong usage (spec/gaps.md "CLI exit codes").
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    // The host of an attached workspace landed its work itself: it records the landing.
    if p.str("record").is_some() || p.str("task").is_some() || p.str("repo").is_some() {
        return record(&p);
    }
    // A clone joined to a coordinator on another machine: the landing check runs there (spec/grpc.md "Landing from
    // another machine").
    if let Some(j) = mascc_stig_git::clone::joined::joined_at(&cwd()) {
        return Ok(remote_land(&p, args, &j));
    }
    if let Some(b) = mascc_stig_hooks::context::broken_here(&cwd()) {
        return Ok(broken_exit("land", p.flag("json"), b.link.why(), &b.sentence));
    }
    big_stack(|| {
        let Some((ctx, db)) = require_enabled()? else { return Ok(2) };
        match land_run(&p, args, &ctx, &db) {
            Ok(code) => Ok(code),
            Err(mascc_stig_check::Error::Policy(e)) => {
                eprintln!("mascc land: {e}");
                Ok(2)
            }
            Err(e) => Err(crate::Error::Msg(e.to_string())),
        }
    })
}

/// `mascc land --record <commit> --task <key> [--target <branch>] [--json]`: the task's work landed in `<commit>`, which
/// its host made (spec/cli.md). Exit 0 recorded, 2 wrong usage, a commit the repository lacks, or no such task.
fn record(p: &Parsed) -> crate::Result<i32> {
    let (Some(commit), Some(task)) = (p.str("record"), p.str("task")) else {
        eprint!("mascc land: --record <commit> and --task <key> go together (--repo with them)\n\n{USAGE}");
        return Ok(2);
    };
    if p.flag("all") || p.str("txn").is_some() || p.flag("dry-run") || p.flag("wait") || p.flag("force") {
        eprint!("mascc land: --record takes only --task, --repo, --target and --json\n\n{USAGE}");
        return Ok(2);
    }
    let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(2) };
    let now = mascc_stig_core::clock::now_ms();
    if let Err(e) = mascc_stig_check::attached::resolve_pending_landings(&db, &ctx) {
        crate::context::log_error(Some(&ctx.data_dir), &format!("pending landings: {e}"));
    }
    let r = match mascc_stig_check::attached::record_landing(&db, &ctx, task, commit, p.str("target"), now) {
        Ok(r) => r,
        Err(mascc_stig_check::Error::Msg(why)) => {
            eprintln!("mascc land: {why}");
            return Ok(2);
        }
        Err(e) => return Err(crate::Error::Msg(e.to_string())),
    };
    if p.flag("json") {
        out(&format!("{}\n", pretty(&json!({ "task": task, "txnId": r.txn, "result": if r.txn.is_some() { "landed" } else { "none" }, "commit": r.commit, "target": r.target, "notified": r.notified, "detached": r.detached, "pending": r.pending }))));
    } else {
        match r.txn {
            Some(id) => out(&format!(
                "task {task}: txn #{id} recorded as landed in {}{}{}\n",
                &r.commit[..r.commit.len().min(10)],
                r.target.as_deref().map(|t| format!(" ({t})")).unwrap_or_default(),
                if r.pending { "; the commit is not here yet: what it means for the other works is worked out when it arrives" } else { "" }
            )),
            None => out(&format!("task {task}: no open work to record{}\n", if r.detached { " (its attachment closed)" } else { "" })),
        }
    }
    Ok(0)
}

/// The workspace a command works on is no longer a working git worktree of the repository: its
/// sentence on stderr, and with `--json` `{"error": {"code": "workspace-broken", "why", "message"}}` on stdout; exit 1.
pub(crate) fn broken_exit(cmd: &str, json_out: bool, why: &str, sentence: &str) -> i32 {
    if json_out {
        out(&format!("{}\n", pretty(&json!({ "error": { "code": mascc_stig_git::git_worktree::link::WORKSPACE_BROKEN, "why": why, "message": sentence } }))));
    }
    eprintln!("mascc {cmd}: {sentence}");
    1
}

/// `mascc land` in a clone whose coordinator is on another machine: publish its state and send every event it has
/// queued (so the coordinator judges what is on this disk and everything the agent did), then ask the coordinator to
/// land its open work (`Commit`): the coordinator fetches the clone's commits from the shared remote, runs the landing
/// check on its store and the git objects, and pushes to the target on the shared remote. Exit codes as for a local
/// landing; 1 also when the coordinator could not be reached.
fn remote_land(p: &Parsed, args: &[String], j: &mascc_stig_git::clone::joined::Joined) -> i32 {
    use mascc_stig_sdk::Backend;
    if p.flag("all") || p.str("txn").is_some() {
        eprintln!("mascc land: in a clone joined to a coordinator on another machine, land its own work (no --all or --txn)");
        return 2;
    }
    // --wait: a deferred landing is asked for again every --poll ms (default 2000) until it is not deferred.
    let poll = p.str("poll").map(js_number).filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64).unwrap_or(2000);
    let client = match remote_client(j, "land") {
        Ok(c) => c,
        Err(code) => return code,
    };
    let max_attempts = p.str("max-attempts").map(js_number).filter(|n| n.is_finite() && *n >= 1.0).map(|n| n as u32);
    let o = mascc_stig_sdk::LandOptions {
        target: p.str("target").map(str::to_string),
        force: p.flag("force"),
        dry_run: p.flag("dry-run"),
        accept: all_values(args, "accept"),
        max_attempts,
        no_defer: p.flag("no-defer"),
    };
    let h = mascc_stig_sdk::TxnHandle::new(j.workspace.id.clone(), "mascc-land".into(), None, None);
    let r = loop {
        let r = match client.commit(&h, &o) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("mascc land: {e}");
                return 1;
            }
        };
        if !(p.flag("wait") && r.result == mascc_stig_sdk::LandOutcome::Deferred) {
            break r;
        }
        std::thread::sleep(std::time::Duration::from_millis(poll));
    };
    let _ = client.close();
    let code = match r.result {
        mascc_stig_sdk::LandOutcome::Landed | mascc_stig_sdk::LandOutcome::WouldLand => 0,
        mascc_stig_sdk::LandOutcome::Rejected => 1,
        mascc_stig_sdk::LandOutcome::Deferred => 3,
        mascc_stig_sdk::LandOutcome::Partial => 4,
    };
    let v = serde_json::to_value(&r).unwrap_or_default();
    if p.flag("json") {
        out(&format!("{}
", pretty(&json!({ "results": [v] }))));
        return code;
    }
    let mut lines = vec![format!(
        "{} txn #{} into {}{}",
        r.result.as_str().to_uppercase(),
        r.txn_id,
        r.target,
        r.reason.as_deref().map(|x| format!(": {x}")).unwrap_or_default()
    )];
    for f in &r.blocking {
        lines.push(format!("  [{}] {} [{}]", f.severity, f.message, f.kind));
    }
    out(&format!("{}
", lines.join("
")));
    code
}

/// For a command in a clone whose coordinator is on another machine (`mascc land`, `abort`, `prepare`): publish its
/// state and send every event it queued, then connect to the coordinator (directly, or through the sandbox's
/// gateway). Err: the exit code, the message printed.
pub(crate) fn remote_client(j: &mascc_stig_git::clone::joined::Joined, cmd: &str) -> Result<mascc_stig_sdk::client::Client, i32> {
    if let Err(e) = mascc_stig_hooks::remote::flush(j) {
        eprintln!("mascc {cmd}: the coordinator ({}) did not take this clone's state: {e}", j.server());
        return Err(1);
    }
    let ca = match j.ca() {
        None => None,
        Some(path) => match std::fs::read(&path) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("mascc {cmd}: the CA file {}: {e}", path.display());
                return Err(1);
            }
        },
    };
    let address = match mascc_proto::Address::parse(&j.server()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mascc {cmd}: the coordinator's address: {e}");
            return Err(1);
        }
    };
    let options = mascc_proto::v1::ConnectionOptions { repo: None, policy: None, policy_files: Some(true), client: concat!("mascc/", env!("CARGO_PKG_VERSION")).into() };
    mascc_stig_sdk::client::Client::connect_remote(address, j.token(), ca, options).map_err(|e| {
        eprintln!("mascc {cmd}: {e}");
        1
    })
}

fn land_run(p: &Parsed, args: &[String], ctx: &RepoContext, db: &mascc_stig_store::SqliteStore) -> mascc_stig_check::Result<i32> {
    let here = locate(&cwd(), &ctx.workspaces).map(|(w, _)| w.to_string_lossy().into_owned()).unwrap_or_else(|| ctx.cwd());
    let txn_arg = p.str("txn");
    let txn_id = txn_arg.map(js_number).filter(|n| n.fract() == 0.0 && n.is_finite()).map(|n| n as i64);
    let by_id = match txn_id {
        Some(id) => db.get_txn(id)?,
        None => None,
    };
    let all = p.flag("all");
    // The integration branch: explicit, else what this workspace's branch was created from, else the main workspace's branch.
    let (own_branch, own_root): (Option<String>, Option<String>) = if txn_arg.is_some() {
        (by_id.as_ref().and_then(|t| t.branch.clone()), by_id.as_ref().map(|t| t.workspace.locator.clone()))
    } else if all {
        (None, None)
    } else {
        let b = db.list_txns(Some("open"), Some(&mascc_stig_git::kinds::id_at(here.as_str())))?.last().and_then(|t| t.branch.clone()).or_else(|| mascc_stig_git::target::branch_at(&here));
        (b, Some(here.clone()))
    };
    // The workspace's id (its row records the target it was made for), not its path.
    let own_id = match (&by_id, own_root.as_deref()) {
        (Some(t), _) if txn_arg.is_some() => Some(t.workspace.id.clone()),
        (_, Some(root)) => Some(mascc_stig_git::kinds::id_at(root)),
        _ => None,
    };
    let Some(target) = land_target(db, ctx, p.str("target"), &here, own_id.as_deref(), own_branch.as_deref())? else {
        eprintln!("mascc land: no target branch found (pass --target <branch>)");
        return Ok(2);
    };
    let mut policy = landing_policy(ctx, &here, &target)?;
    sync(db, ctx, &target, mascc_stig_core::clock::now_ms())?;

    let queue: Vec<TxnRow> = if let Some(arg) = txn_arg {
        let Some(t) = by_id else {
            eprintln!("mascc land: no work with id {arg}");
            return Ok(2);
        };
        vec![t]
    } else if all {
        landable(db, ctx, &target)?
    } else {
        if let Some(b) = ctx.workspace_of(std::path::Path::new(&here)).and_then(|ws| mascc_stig_check::workspaces::broken(ctx, &ws, Some(&target))) {
            return Ok(broken_exit("land", p.flag("json"), b.why, &b.sentence));
        }
        let open = db.list_txns(Some("open"), Some(&mascc_stig_git::kinds::id_at(here.as_str())))?;
        // No hook opened work here: the workspace's commits are its work, judged from their diff.
        let from_diff = match open.last() {
            Some(_) => None,
            None => match ctx.workspace_of(std::path::Path::new(&here)) {
                Some(ws) => mascc_stig_check::workspaces::open_from_diff(db, ctx, &ws, &target, mascc_stig_core::clock::now_ms())?,
                None => None,
            },
        };
        let Some(last) = open.last().cloned().or(from_diff) else {
            eprintln!("mascc land: no open work in this workspace");
            return Ok(2);
        };
        vec![last]
    };
    // An attached workspace's work is landed by its host (`land --record`), never here.
    if let Some(t) = queue.iter().find(|t| t.workspace.kind == mascc_stig_core::workspace::ATTACHED) {
        eprintln!("mascc land: {}", mascc_stig_check::attached::land_refusal(t, None));
        return Ok(2);
    }
    let max_attempts = match p.str("max-attempts") {
        Some(s) => {
            let n = js_number(s);
            if n.is_nan() {
                1
            } else {
                n.max(1.0) as i64
            }
        }
        None => 3,
    };
    let poll = match p.str("poll") {
        Some(s) => {
            let n = js_number(s);
            if n.is_nan() {
                10
            } else {
                n.max(10.0) as u64
            }
        }
        None => 2000,
    };
    let opts = LandOptions {
        target: target.clone(),
        force: p.flag("force"),
        dry_run: p.flag("dry-run"),
        accept: all_values(args, "accept"),
        max_attempts,
        no_defer: p.flag("no-defer"),
        ..Default::default()
    };
    let mut fin: HashMap<i64, LandResult> = HashMap::new();
    // A merge queue pass over everything pending; deferred landings get another pass whenever a pass landed something.
    // With --wait, keep passing, `poll` apart, until nothing is deferred.
    let mut pending = queue.clone();
    // An error after something landed: the results so far are still printed (the target moved), then the error.
    let mut failed: Option<mascc_stig_check::Error> = None;
    'passes: loop {
        let mut deferred: Vec<TxnRow> = vec![];
        let mut landed = 0;
        for txn in &pending {
            let (r, pol) = match land_txn(db, ctx, txn, &here, &opts) {
                Ok(v) => v,
                Err(e) if fin.values().any(|r| r.result == "landed" || r.result == "partial") => {
                    failed = Some(e);
                    break 'passes;
                }
                Err(e) => return Err(e),
            };
            policy = pol;
            if r.result == "deferred" {
                deferred.push(txn.clone());
            } else if r.result == "landed" || r.result == "partial" {
                landed += 1;
            }
            fin.insert(txn.id, r);
        }
        if deferred.is_empty() || (landed == 0 && !p.flag("wait")) {
            break;
        }
        if landed == 0 {
            std::thread::sleep(std::time::Duration::from_millis(poll));
        }
        pending = deferred;
    }
    let done: Vec<&TxnRow> = queue.iter().filter(|t| fin.contains_key(&t.id)).collect();
    let results: Vec<&LandResult> = done.iter().map(|t| &fin[&t.id]).collect();
    let json_out = p.flag("json");
    if !json_out {
        let c = Colors::auto();
        out(&format!("policy: {} (target {target})\n", policy.source.as_deref().unwrap_or("built-in defaults")));
        for (i, r) in results.iter().enumerate() {
            // A store that can't be read now doesn't hide what happened: the row as it was is enough to show it.
            let t = db.get_txn(done[i].id).ok().flatten().unwrap_or_else(|| done[i].clone());
            out(&render(r, &t, &policy, &c));
        }
    }
    let count = |k: &str| results.iter().filter(|r| r.result == k).count();
    if json_out {
        let v = json!({
            "target": target,
            "policySource": policy.source,
            "results": results.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            "accumulated": accumulated_json(db).unwrap_or_else(|_| json!([])),
        });
        out(&format!("{}\n", pretty(&v)));
    } else if all {
        let deferred = count("deferred");
        out(&format!("{}/{} landed{}\n", count("landed"), results.len(), if deferred > 0 { format!(", {deferred} deferred") } else { String::new() }));
    }
    if results.is_empty() && all && !json_out {
        out("nothing ready to land\n");
    }
    if let Some(e) = failed {
        eprintln!("mascc land: {e}");
        return Ok(1);
    }
    Ok(if count("rejected") > 0 {
        1
    } else if count("partial") > 0 {
        4
    } else if count("deferred") > 0 {
        3
    } else {
        0
    })
}

fn short(s: Option<&str>) -> String {
    s.map(|s| s.chars().take(7).collect()).unwrap_or_else(|| "—".into())
}

/// `padEnd(11)` of a check's source.
fn pad11(s: &str) -> String {
    format!("{s:<11}")
}

/// The findings at "warn", one line each (their location, severity, message and kind; no fix hint).
fn warn_lines(r: &LandResult, c: &Colors) -> Vec<String> {
    let sev = |_s: Severity, t: &str| c.yellow(t);
    let dim = |t: &str| c.dim(t);
    let searched = |f: &&mascc_stig_core::Finding| f.kind == "stale_read" && f.message.ends_with(mascc_stig_check::check::SEARCHED_ONLY);
    let mut out: Vec<String> = r
        .warnings
        .iter()
        .filter(|f| !searched(f))
        .filter_map(|f| diagnostic_lines(f, &DiagnosticStyle { severity: Some(&sev), dim: Some(&dim), indent: "    ", target: Some(&r.target), verbose: false }).into_iter().next())
        .collect();
    // Stale reads of files the work only searched: one line for all of them.
    let mut files: Vec<&str> = r.warnings.iter().filter(searched).filter_map(|f| f.path.as_deref()).collect();
    files.dedup();
    if !files.is_empty() {
        let shown = files.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        let more = if files.len() > 5 { format!(" and {} more", files.len() - 5) } else { String::new() };
        out.push(format!(
            "    {}  {} you only searched changed on {} since (a search's hits, not reads: {shown}{more})  {}",
            c.yellow("medium"),
            plural(files.len() as i64, "file"),
            r.target,
            dim("[stale_read]")
        ));
    }
    out
}

fn render(r: &LandResult, txn: &TxnRow, policy: &Policy, c: &Colors) -> String {
    let mut lines: Vec<String> = vec![];
    lines.push(format!("{}  {} → {}", c.bold(&format!("txn #{}", r.txn_id)), workspace_label(Some(txn.locator()), txn.branch.as_deref()), r.target));
    if let Some(p) = &r.prepared {
        let moved = if p.moved {
            c.yellow(&format!("; {} moved since (now {}): validated again", r.target, short(r.validated_at.first().map(String::as_str))))
        } else {
            format!("; {} has not moved since", r.target)
        };
        lines.push(format!("  prepared    against {}@{}{moved}", r.target, short(p.base.as_deref())));
    }
    let sev = |_s: Severity, t: &str| c.red(t);
    let dim = |t: &str| c.dim(t);
    if !policy.landing.validate {
        lines.push(format!("  validation  {}", c.dim("off (landing.validate = false)")));
    } else if !r.blocking.is_empty() {
        lines.push(format!("  validation  {} blocked by {} of rules at \"error\":", c.red("✗"), plural(r.blocking.len() as i64, "finding")));
        for f in &r.blocking {
            lines.extend(diagnostic_lines(f, &DiagnosticStyle { severity: Some(&sev), dim: Some(&dim), indent: "    ", target: Some(&r.target), verbose: false }));
        }
        if r.notified > 0 {
            lines.push(c.dim(&format!("    (queued {} for the agent of this work)", plural(r.notified, "warning"))));
        }
        if !r.warnings.is_empty() {
            lines.push(format!("    and {} at \"warn\" (not blocking):", r.warnings.len()));
            lines.extend(warn_lines(r, c));
        }
    } else if (r.result != "rejected" && r.result != "deferred") || r.candidate.is_some() || !r.checks.is_empty() {
        let below = if r.below_threshold > 0 { c.dim(&format!(" ({} at \"warn\")", r.below_threshold)) } else { String::new() };
        lines.push(format!("  validation  {} no blocking findings{below}", c.green("✓")));
        lines.extend(warn_lines(r, c));
    }
    if r.uncaptured {
        lines.push(format!("  reads       {}", c.dim("none recorded (no hook saw this work): judged from its diff; stale reads not checked")));
    }
    if let Some(cand) = &r.candidate {
        let att = if r.attempts > 1 { c.yellow(&format!(" (attempt {}: target moved)", r.attempts)) } else { String::new() };
        lines.push(format!(
            "  candidate   {} of {} onto {}@{} → {}{att}",
            policy.landing.strategy,
            txn.branch.as_deref().unwrap_or("null"),
            r.target,
            short(r.target_tip.as_deref()),
            short(Some(cand))
        ));
    }
    if !r.resolved.is_empty() {
        lines.push(format!("  resolved    {}: concurrent additions of new definitions, kept both", r.resolved.join(", ")));
    }
    for ch in &r.checks {
        let timed_out = if ch.timed_out { format!(" {}", c.red(&format!("timed out after {}", format_duration(policy.landing.timeout_ms)))) } else { String::new() };
        lines.push(format!(
            "  {} {} {}{timed_out} {}",
            pad11(ch.source),
            if ch.ok { c.green("✓") } else { c.red("✗") },
            ch.command,
            c.dim(&format!("({})", fmt_duration(Some(ch.ms as f64))))
        ));
        let o = ch.output.trim();
        if !ch.ok && !o.is_empty() {
            let ls: Vec<&str> = o.split('\n').collect();
            for l in &ls[ls.len().saturating_sub(8)..] {
                lines.push(c.dim(&format!("      {l}")));
            }
        }
    }
    match r.result {
        "landed" => lines.push(format!(
            "  result      {} {} → {}{}",
            c.green("LANDED"),
            r.target,
            short(r.candidate.as_deref()),
            if r.notified > 0 { c.dim(&format!("; warned other agents ({})", r.notified)) } else { String::new() }
        )),
        "would-land" => lines.push(format!("  result      {} (dry run)", c.cyan("WOULD LAND"))),
        "partial" => {
            lines.push(format!(
                "  result      {} {} → {}: landed {}, held {}",
                c.yellow("PARTIAL"),
                r.target,
                short(r.candidate.as_deref()),
                plural(r.landed_checkpoints.len() as i64, "checkpoint"),
                r.held.len()
            ));
            for h in &r.held {
                lines.push(c.dim(&format!("    held {} {} — {}", short(Some(&h.commit)), js_slice(&h.subject, 40), h.why)));
            }
            lines.push(c.dim(&format!("  next        rebase onto {} (the landed commits drop out), then recover the held ones", r.target)));
        }
        "deferred" => {
            let waits = if r.waits_for.is_empty() { "it".to_string() } else { r.waits_for.iter().map(|id| format!("txn #{id}")).collect::<Vec<_>>().join(", ") };
            lines.push(format!("  result      {}: {}; land again once {waits} lands (or use --wait)", c.yellow("DEFERRED"), r.reason.as_deref().unwrap_or("null")));
        }
        _ => {
            lines.push(format!("  result      {}: {}", c.red("REJECTED"), r.reason.as_deref().unwrap_or("null")));
            if !r.reserved.is_empty() {
                lines.push(c.dim(&format!(
                    "  priority    after repeated rejections, {} {} reserved for this task's next attempt",
                    r.reserved.join(", "),
                    if r.reserved.len() == 1 { "is" } else { "are" }
                )));
            }
        }
    }
    for u in &r.unrecorded {
        lines.push(format!("  {} {u}", c.yellow("not recorded")));
    }
    format!("{}\n\n", lines.join("\n"))
}

/// `s.slice(0, n)` in UTF-16 units.
fn js_slice(s: &str, n: usize) -> String {
    crate::format::js_slice(s, n)
}
