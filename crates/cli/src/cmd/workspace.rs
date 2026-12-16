//! mascc workspace new | list | show | remove | prune | publish: the workspaces of the repository, of every kind
//!. The local kind's (`git-worktree`) are the ones git lists, with what mascc recorded about them; a
//! workspace of another kind is the store's row, and what it published. `mascc workspace new --kind clone` makes a
//! clone of the repository's shared remote; `mascc worktree new` (cmd/worktree.rs) makes a `git-worktree` workspace.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::format::Colors;
use mascc_stig_hooks::context::{cwd, require_enabled};
use mascc_stig_hooks::workspace::{clean_workspace, create_clone, main_root, must_keep, remove_clone, remove_workspace, NewClone};
use mascc_stig_core::policy::load_policy;
use mascc_stig_core::workspace::{is_clone_kind, CLONE, GIT_WORKTREE, SANDBOX};
use mascc_stig_core::{Workspace, WorkspaceRow};
use mascc_stig_git::gitinfo::{find_repo, locate, read_head};
use mascc_stig_git::target::{foreign_base, integration_target, TargetHints};
use mascc_stig_git::RepoContext;
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{json, Value};
use std::path::Path;

const USAGE: &str = include_str!("../../help/workspace.txt");

fn opts() -> Vec<crate::args::Opt> {
    vec![
        flag("json"),
        flag("dry-run"),
        string("kind"),
        string("remote"),
        string("branch"),
        string("from"),
        string("target"),
        string("task"),
        string("dir"),
        flag("background"),
        string("server"),
        string("token"),
        string("ca"),
        string("agent"),
        string("gateway"),
        string("repo"),
        string("base"),
        string("start"),
        string("title"),
        string("for"),
        string("max-per-delivery"),
        string("interruptions-per-hour"),
        string("reason"),
        string("until"),
        flag("no-dir"),
        string("root"),
        string("content"),
    ]
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let sub = args.first().map(String::as_str);
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    match sub {
        None => {
            out(USAGE);
            return Ok(1);
        }
        Some("--help") | Some("-h") => {
            out(USAGE);
            return Ok(0);
        }
        Some(s) if !["new", "list", "show", "remove", "prune", "publish", "join", "remote", "attach", "hold", "resume", "release"].contains(&s) => {
            eprint!("mascc workspace: unknown subcommand '{s}'\n\n{USAGE}");
            return Ok(1);
        }
        _ => {}
    }
    let sub = sub.unwrap();
    let p = match parse_cli(&format!("workspace {sub}"), rest, &opts(), USAGE, true) {
        Cli::Run(p) => p,
        Cli::Exit(c) => return Ok(c),
    };
    if sub == "publish" {
        return publish(&p);
    }
    if sub == "join" {
        return join(&p);
    }
    if sub == "new" && p.str("kind") == Some(SANDBOX) {
        return new_sandbox(&p);
    }
    if sub == "attach" {
        return attach(&p);
    }
    if sub == "hold" || sub == "resume" {
        return hold_or_resume(&p, sub == "hold");
    }
    if sub == "release" {
        return release(&p);
    }
    let Some((ctx, db)) = require_enabled()? else { return Ok(1) };
    let now = mascc_stig_core::clock::now_ms();
    let json_out = p.flag("json");
    match sub {
        "new" => new(&ctx, &db, &p, now),
        "show" => show(&ctx, &db, p.positionals.first().map(String::as_str), json_out),
        "remove" => remove(&ctx, &db, p.positionals.first().map(String::as_str), json_out, now),
        "prune" => prune(&ctx, &db, p.flag("dry-run"), json_out, now),
        "remote" => remote(&ctx, &db, &p),
        _ => list(&ctx, &db, json_out),
    }
}

/// `mascc workspace hold --task <key> [--reason <text>] [--until <duration>] [--repo <repository>] [--json]` and
/// `mascc workspace resume --task <key> [--repo <repository>] [--json]`: the task's open work waits (for a person, as its
/// host knows) or works again (spec/store.md §5.2 "Held"). While held, its lease does not expire and an attached work is
/// not abandoned; other agents are told it is paused. Exit 0 done (a resume of a work that was not held too), 2 wrong
/// usage, a repository mascc is not set up in, or no open work for the task.
fn hold_or_resume(p: &crate::args::Parsed, hold: bool) -> crate::Result<i32> {
    let sub = if hold { "hold" } else { "resume" };
    let usage = |why: &str| {
        eprintln!("mascc workspace {sub}: {why}");
        if p.flag("json") {
            out(&format!("{}\n", json!({ "error": why })));
        }
        Ok(2)
    };
    let Some(task) = p.str("task") else { return usage("--task is required") };
    if !hold && (p.str("reason").is_some() || p.str("until").is_some()) {
        return usage("--reason and --until go with hold");
    }
    let reason = p.str("reason").map(str::trim).filter(|r| !r.is_empty());
    let until_ms = match p.str("until") {
        Some(u) => match mascc_stig_core::policy::parse_duration(u) {
            Some(ms) => Some(ms),
            None => return usage(&format!("--until: expected a duration such as 90m, 8h or 2d, got {u:?}")),
        },
        None => None,
    };
    let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(2) };
    let now = mascc_stig_core::clock::now_ms();
    let Some(txn) = mascc_stig_check::attached::open_work_of_task(&db, task).map_err(|e| crate::Error::Msg(e.to_string()))? else {
        return usage(&format!("no open work for task {task}"));
    };
    let ttl = load_policy(Some(Path::new(&txn.workspace.locator)), &ctx.repo.common_dir).or_else(|_| load_policy(None, &ctx.repo.common_dir)).map(|p| p.lease_ttl_ms).unwrap_or_else(|_| mascc_stig_core::policy::default_policy().lease_ttl_ms);
    let until = until_ms.map(|ms| now + ms);
    let done = db.with_tx(|db| {
        if hold {
            mascc_stig_store::lease::hold(db, txn.id, now, ttl, reason, until)?;
            Ok(true)
        } else {
            mascc_stig_store::lease::resume(db, txn.id, now, ttl, &json!({ "explicit": true }))
        }
    })?;
    if p.flag("json") {
        let v = if hold {
            json!({ "task": task, "txnId": txn.id, "held": true, "reason": reason, "since": now, "until": until })
        } else {
            json!({ "task": task, "txnId": txn.id, "resumed": done })
        };
        out(&format!("{}\n", v));
    } else if hold {
        let why = reason.map(|r| format!(": {r}")).unwrap_or_default();
        let till = match until_ms {
            Some(ms) => format!("before it resumes or {} pass", mascc_stig_core::policy::format_duration(ms)),
            None => "until it resumes".into(),
        };
        out(&format!("task {task}: txn #{} paused{why}; it keeps its locks and reservation {till}\n", txn.id));
    } else if done {
        out(&format!("task {task}: txn #{} resumed\n", txn.id));
    } else {
        out(&format!("task {task}: txn #{} was not paused\n", txn.id));
    }
    Ok(0)
}

/// `mascc workspace release --task <key> [--repo <repository>] [--json]`: this host gives up the task's open attached
/// work, for another host's attach of the task to continue it (spec/distributed.md "A work's current host"). Exit 0
/// released (or released already), 2 wrong usage, a repository mascc is not set up in, no open work for the task, a work
/// not in an attached workspace, or a work another host continues.
fn release(p: &crate::args::Parsed) -> crate::Result<i32> {
    let usage = |why: &str| {
        eprintln!("mascc workspace release: {why}");
        if p.flag("json") {
            out(&format!("{}\n", json!({ "error": why })));
        }
        Ok(2)
    };
    let Some(task) = p.str("task") else { return usage("--task is required") };
    let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(2) };
    let now = mascc_stig_core::clock::now_ms();
    let r = match mascc_stig_check::attached::release(&db, &ctx, task, now) {
        Ok(r) => r,
        Err(mascc_stig_check::Error::Msg(m)) => return usage(&m),
        Err(e) => return Err(crate::Error::Msg(e.to_string())),
    };
    if p.flag("json") {
        out(&format!("{}\n", json!({ "task": task, "txnId": r.txn.id, "work": r.txn.global_id(), "released": !r.already, "detached": r.detached })));
    } else if r.already {
        out(&format!("task {task}: txn #{} ({}) was released already; the next attach of the task continues it\n", r.txn.id, r.txn.global_id()));
    } else {
        out(&format!("task {task}: txn #{} ({}) released; the next attach of the task, on any host, continues it\n", r.txn.id, r.txn.global_id()));
    }
    Ok(0)
}

/// `mascc workspace attach (<dir> | --no-dir [--root <path>]) --repo <repository> [--start <commit>] [--base <commit>] --task <key> [--agent <name>] [--target <branch>]
/// [--max-per-delivery <n>] [--interruptions-per-hour <n>] [--json]`: attach a directory another program manages to the task (spec/store.md §7.4), writing nothing in it. Exit 0
/// attached (its id on stdout), 2 wrong usage or a repository mascc is not set up in or a directory or base it refuses.
fn attach(p: &crate::args::Parsed) -> crate::Result<i32> {
    let usage = |why: &str| {
        eprintln!("mascc workspace attach: {why}");
        if p.flag("json") {
            out(&format!("{}\n", json!({ "error": why })));
        }
        Ok(2)
    };
    let no_dir = p.flag("no-dir");
    let dir = match (p.positionals.first(), no_dir, p.str("root")) {
        (Some(_), true, _) => return usage("give <dir> or --no-dir, not both"),
        (_, false, Some(_)) => return usage("--root goes with --no-dir"),
        (None, false, None) => return usage("which directory? (or --no-dir, for work in a sandbox this machine can't read)"),
        (Some(d), false, None) => Some(d.as_str()),
        (None, true, root) => root,
    };
    let (Some(repo), Some(task)) = (p.str("repo"), p.str("task")) else { return usage("--repo and --task are required") };
    if p.str("start").is_none() && p.str("base").is_none() {
        return usage("--start or --base is required");
    }
    let limit = |name: &str, parse: fn(&str) -> Result<mascc_stig_check::attached::Limit, String>| p.str(name).map(parse).transpose();
    let max_per_delivery = match limit("max-per-delivery", mascc_stig_check::attached::Limit::per_delivery) {
        Ok(l) => l,
        Err(why) => return usage(&why),
    };
    let interruptions_per_hour = match limit("interruptions-per-hour", mascc_stig_check::attached::Limit::per_hour) {
        Ok(l) => l,
        Err(why) => return usage(&why),
    };
    let content = match crate::cmd::sync::process_content(p.str("content")) {
        Ok(c) => c,
        Err(why) => return usage(&why),
    };
    let Some(ctx) = mascc_stig_hooks::context::resolve_context(Path::new(repo)) else { return usage(&format!("{repo} is not inside a git repository")) };
    // Under MASCC_STORE the store is made at its first use (spec/distributed.md §5).
    if let Err(why) = mascc_stig_hooks::context::make_store_at_first_use(&ctx, "mascc workspace attach") {
        return usage(&why);
    }
    if !ctx.is_enabled() {
        return usage(&format!("mascc is not set up in {repo} (run `mascc setup` there): {}", mascc_stig_core::home::not_set_up_cause(&ctx.repo.common_dir)));
    }
    let db = crate::context::open_store(&ctx.db_path)?;
    let now = mascc_stig_core::clock::now_ms();
    if no_dir && dir.is_some_and(|d| !Path::new(d).is_absolute()) {
        return usage(&format!("--root {} is not an absolute path (the checkout's path in its sandbox)", dir.unwrap_or_default()));
    }
    let abs = dir.map(|d| if Path::new(d).is_absolute() { Path::new(d).to_path_buf() } else { cwd().join(d) });
    let ttl = load_policy(None, &ctx.repo.common_dir).map(|p| p.lease_ttl_ms).unwrap_or(30 * 60_000);
    let args = mascc_stig_check::attached::AttachArgs {
        dir: abs.as_deref(),
        no_dir,
        start: p.str("start"),
        base: p.str("base"),
        task,
        target: p.str("target"),
        agent: p.str("agent"),
        title: p.str("title"),
        for_whom: p.str("for"),
        max_per_delivery,
        interruptions_per_hour,
        lease_ttl_ms: ttl,
        now,
        content,
    };
    let done = match mascc_stig_check::attached::attach(&db, &ctx, &args) {
        Ok(d) => d,
        Err(mascc_stig_check::Error::Msg(why)) => {
            eprintln!("mascc workspace attach: {why}");
            if p.flag("json") {
                out(&format!("{}\n", json!({ "error": why })));
            }
            return Ok(2);
        }
        Err(e) => return Err(crate::Error::Msg(e.to_string())),
    };
    let a = &done.attachment;
    if let Some(r) = &done.replaced {
        eprintln!("mascc workspace attach: {} was attached to the task {}; that attachment is closed", a.root, r.task);
    }
    if p.flag("json") {
        let prev = done.previous.as_ref().map(|x| json!({ "dir": x.root, "base": x.base }));
        let replaced = done.replaced.as_ref().map(|r| json!({ "task": r.task }));
        out(&format!(
            "{}\n",
            mascc_stig_core::json::pretty(&json!({ "id": a.id, "kind": mascc_stig_core::workspace::ATTACHED, "dir": a.root, "no_dir": a.no_dir, "base": a.base, "task": a.task, "target": a.target, "agent": a.agent, "title": a.title, "for": a.for_whom, "txn": done.txn, "previous": prev, "replaced": replaced, "base_from": done.base_from, "max_per_delivery": done.limits.max_per_delivery, "interruptions_per_hour": done.limits.interruptions_per_hour, "content": mascc_stig_store::log::workspace_content(&db, &a.id)? }))
        ));
    } else {
        out(&format!("{}\n", a.id));
    }
    Ok(0)
}

/// The workspace a command names: an id the store knows, or a directory inside one of the local kind's workspaces.
fn find(ctx: &RepoContext, db: &SqliteStore, given: &str) -> crate::Result<Option<Workspace>> {
    if let Some(r) = db.find_workspace(given)? {
        return Ok(Some(r.workspace));
    }
    let abs = if Path::new(given).is_absolute() { Path::new(given).to_path_buf() } else { cwd().join(given) };
    Ok(locate(&abs, &ctx.workspaces).map(|l| ctx.workspace_at(&l.workspace_root)))
}

/// One workspace as `list` and `show` show it.
fn describe(ctx: &RepoContext, db: &SqliteStore, ws: &Workspace, rec: Option<&WorkspaceRow>, configured: &(Option<String>, Option<String>)) -> crate::Result<Value> {
    let local = ws.kind == GIT_WORKTREE && ws.is_here();
    let head = if local {
        find_repo(&ws.locator).map(|r| read_head(&r)).unwrap_or_default()
    } else {
        // Another kind: what it published (its HEAD; its branch is the store's record).
        mascc_stig_git::gitinfo::HeadInfo { branch: None, commit: mascc_stig_git::kinds::content(ws).and_then(|c| c.head()) }
    };
    let branch = head.branch.clone().or_else(|| rec.and_then(|r| r.branch.clone()));
    let txn = db.list_txns(Some("open"), Some(&ws.id))?.pop();
    let main = main_root(&ctx.repo);
    let is_main = local && main.as_deref() == Some(Path::new(&ws.locator));
    let target = integration_target(
        &ctx.repo,
        &TargetHints { recorded: rec.and_then(|r| r.target.as_deref()), configured: configured.0.as_deref(), setup: configured.1.as_deref(), branch: branch.as_deref(), ..Default::default() },
    );
    let base = rec.and_then(|r| r.base_commit.clone()).or_else(|| txn.as_ref().and_then(|t| t.base_commit.clone()));
    let foreign = match &target {
        Some(t) if !is_main && branch.as_deref() != Some(t.as_str()) => foreign_base(&ctx.repo.workspace_root, base.as_deref(), t, branch.as_deref()),
        _ => None,
    };
    Ok(json!({
        "id": ws.id, "kind": ws.kind, "machine": ws.machine, "path": ws.locator, "branch": branch, "head": head.commit, "main": is_main,
        "origin": rec.map(|r| r.origin.clone()), "owner": rec.and_then(|r| r.owner.clone()),
        "target": target, "base": base, "txn": txn.as_ref().map(|t| t.id),
        "task": rec.and_then(|r| r.task_key.clone()).or_else(|| txn.as_ref().and_then(|t| t.task_key.clone())),
        "foreignBase": foreign.map(|f| json!({ "from": f.from, "commits": f.commits.len() })),
    }))
}

/// The repository's configured targets: the policy's `target`, and the one `mascc setup` recorded.
fn configured(ctx: &RepoContext, db: &SqliteStore) -> crate::Result<(Option<String>, Option<String>)> {
    let here = locate(cwd(), &ctx.workspaces).map(|l| l.workspace_root).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let policy = load_policy(Some(&here), &ctx.repo.common_dir)?;
    Ok((policy.target, db.get_meta("target")?))
}

/// Every workspace: the local kind's ones git lists (the main checkout first), then the store's others (not removed).
fn list(ctx: &RepoContext, db: &SqliteStore, json_out: bool) -> crate::Result<i32> {
    let configured = configured(ctx, db)?;
    let mut rows: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in &ctx.workspaces {
        let ws = ctx.workspace_at(root);
        let rec = db.get_workspace(&ws.id)?;
        rows.push(describe(ctx, db, &ws, rec.as_ref(), &configured)?);
        seen.insert(ws.id);
    }
    for r in db.list_workspaces(false)? {
        if seen.insert(r.workspace.id.clone()) && !(r.workspace.kind == GIT_WORKTREE && r.workspace.is_here()) {
            rows.push(describe(ctx, db, &r.workspace, Some(&r), &configured)?);
        }
    }
    if json_out {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(rows))));
        return Ok(0);
    }
    let c = Colors::auto();
    for r in &rows {
        print_row(&c, r);
    }
    Ok(0)
}

fn print_row(c: &Colors, r: &Value) {
    let s = |k: &str| r[k].as_str().map(str::to_string);
    let origin_note = if r["main"] == json!(true) {
        "main checkout".to_string()
    } else {
        match s("origin").as_deref() {
            Some("mascc") => "created by mascc".into(),
            Some("claude-code") => "created by Claude Code (via mascc)".into(),
            Some("steered") => "created by mascc (for a second session in a checkout)".into(),
            Some("registered") => "registered by its harness".into(),
            Some(_) => "created by its harness (recorded by mascc)".into(),
            None => "not created by mascc".into(),
        }
    };
    let mut notes = vec![origin_note];
    if s("kind").as_deref() != Some(GIT_WORKTREE) {
        notes.push(format!("kind {}", s("kind").unwrap_or_default()));
    }
    if let (Some(t), false) = (s("target"), r["main"] == json!(true)) {
        notes.push(format!("lands into {t}"));
    }
    if let Some(t) = r["txn"].as_i64() {
        notes.push(format!("txn #{t}"));
    }
    if let Some(t) = s("task") {
        notes.push(format!("task {t}"));
    }
    let branch = match s("branch") {
        Some(b) => c.cyan(&b),
        None => c.yellow("(detached: gets a branch when it lands)"),
    };
    out(&format!("{}  {branch}\n  {}\n", s("path").unwrap_or_default(), notes.join(", ")));
    if let Value::Object(f) = &r["foreignBase"] {
        let n = f["commits"].as_i64().unwrap_or(0);
        let target = s("target").unwrap_or_default();
        let from = f["from"].as_str().unwrap_or("another branch");
        out(&format!(
            "  {}: landing would bring {n} commit{} along (rebase it onto {target})\n",
            c.red(&format!("started from {from}, not {target}")),
            if n == 1 { "" } else { "s" }
        ));
    }
}

/// One workspace, by id or by a directory inside it (default: the current directory).
fn show(ctx: &RepoContext, db: &SqliteStore, given: Option<&str>, json_out: bool) -> crate::Result<i32> {
    let given = given.map(str::to_string).unwrap_or_else(|| cwd().to_string_lossy().into_owned());
    let Some(ws) = find(ctx, db, &given)? else {
        eprintln!("mascc workspace show: {given} is not a workspace of this repository");
        return Ok(1);
    };
    let rec = db.get_workspace(&ws.id)?;
    let configured = configured(ctx, db)?;
    let row = describe(ctx, db, &ws, rec.as_ref(), &configured)?;
    if json_out {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&row)));
        return Ok(0);
    }
    out(&format!("id       {}\nkind     {}\nmachine  {}\n", ws.id, ws.kind, ws.machine));
    print_row(&Colors::auto(), &row);
    Ok(0)
}

/// Remove a workspace. Of the local kind: its git worktree (`git worktree remove --force`) and, if mascc created it,
/// its branch when it has no commits beyond its base. Of another kind: its record (its files are its harness's).
fn remove(ctx: &RepoContext, db: &SqliteStore, given: Option<&str>, json_out: bool, now: i64) -> crate::Result<i32> {
    let Some(given) = given else {
        eprint!("mascc workspace remove: which workspace?\n\n{USAGE}");
        return Ok(1);
    };
    let Some(ws) = find(ctx, db, given)? else {
        eprintln!("mascc workspace remove: {given} is not a workspace of this repository");
        return Ok(1);
    };
    if is_clone_kind(&ws.kind) {
        let r = remove_clone(ctx, db, &ws, now).map_err(crate::Error::Msg)?;
        if json_out {
            out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "removed": r.path, "id": ws.id, "kind": ws.kind, "branchDeleted": r.branch_deleted, "branchKept": r.branch_kept }))));
        } else {
            let tail = match (&r.branch_deleted, &r.branch_kept) {
                (Some(d), _) => format!(" and its branch {d}"),
                (None, Some(k)) => format!(" (branch kept: {k})"),
                _ => String::new(),
            };
            out(&format!("removed the clone {}{tail}\n", r.path));
        }
        return Ok(0);
    }
    if ws.kind == mascc_stig_core::workspace::ATTACHED {
        // Its directory is its host's: only the attachment goes (its open work is then abandoned, as for any workspace
        // that is gone).
        mascc_stig_check::attached::detach(db, ctx, &ws.id, now).map_err(|e| crate::Error::Msg(e.to_string()))?;
        if json_out {
            out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "removed": ws.locator, "id": ws.id, "kind": ws.kind, "branchDeleted": null, "branchKept": null }))));
        } else {
            out(&format!("detached {} ({}): its files are its host's, untouched\n", ws.locator, ws.id));
        }
        return Ok(0);
    }
    if ws.kind != GIT_WORKTREE || !ws.is_here() {
        db.with_tx(|db| db.mark_workspace_removed(&ws.id, now))?;
        if json_out {
            out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "removed": ws.locator, "id": ws.id, "kind": ws.kind, "branchDeleted": null, "branchKept": null }))));
        } else {
            out(&format!("removed the record of {} ({}, kind {})\n", ws.locator, ws.id, ws.kind));
        }
        return Ok(0);
    }
    let main = main_root(&ctx.repo);
    if main.as_deref() == Some(Path::new(&ws.locator)) {
        eprintln!("mascc workspace remove: {given} is the main checkout, which can't be removed");
        return Ok(1);
    }
    let r = remove_workspace(ctx, Some(db), Path::new(&ws.locator), now).map_err(crate::Error::Msg)?;
    if json_out {
        out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "removed": r.path, "id": ws.id, "kind": ws.kind, "branchDeleted": r.branch_deleted, "branchKept": r.branch_kept }))));
    } else {
        let tail = match (&r.branch_deleted, &r.branch_kept) {
            (Some(d), _) => format!(" and its branch {d}"),
            (None, Some(k)) => format!(" (branch kept: {k})"),
            _ => String::new(),
        };
        out(&format!("removed {}{tail}\n", r.path));
    }
    Ok(0)
}

/// Remove the workspaces mascc created that hold nothing to lose.
fn prune(ctx: &RepoContext, db: &SqliteStore, dry: bool, json_out: bool, now: i64) -> crate::Result<i32> {
    let mut rows: Vec<(Value, String)> = Vec::new();
    for w in db.list_workspaces(false)?.into_iter().filter(|w| !["adopted", "registered"].contains(&w.origin.as_str()) && w.workspace.kind == GIT_WORKTREE && w.workspace.is_here()) {
        let path = w.workspace.locator.clone();
        if dry {
            let (reason, would) = if !Path::new(&path).exists() {
                (Some("already gone (only the record)".to_string()), true)
            } else {
                let keep = must_keep(ctx, db, &w, now).map_err(crate::Error::Msg)?;
                let would = keep.is_none();
                (keep, would)
            };
            let line = format!("{} {}{}{}", if would { "would remove" } else { "keep" }, path, branch_note(&w.branch), reason_note(&reason));
            rows.push((json!({ "path": path, "branch": w.branch, "removed": false, "reason": reason, "wouldRemove": would }), line));
        } else {
            let c = clean_workspace(ctx, db, &w, now);
            let line = format!("{} {}{}{}", if c.removed { "removed" } else { "kept" }, c.path, branch_note(&c.branch), reason_note(&c.reason));
            rows.push((json!({ "path": c.path, "branch": c.branch, "removed": c.removed, "reason": c.reason }), line));
        }
    }
    if json_out {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(rows.into_iter().map(|r| r.0).collect()))));
        return Ok(0);
    }
    if rows.is_empty() {
        out("no workspaces created by mascc\n");
    }
    for (_, line) in rows {
        out(&format!("{line}\n"));
    }
    Ok(0)
}

fn branch_note(b: &Option<String>) -> String {
    b.as_ref().filter(|b| !b.is_empty()).map(|b| format!(" ({b})")).unwrap_or_default()
}

fn reason_note(r: &Option<String>) -> String {
    r.as_ref().filter(|r| !r.is_empty()).map(|r| format!(": {r}")).unwrap_or_default()
}

/// `mascc workspace new --kind clone <name>`: a clone of the repository's shared remote (`--remote`, first clone only;
/// default a bare repository in the state directory), on a new branch; `--kind git-worktree` is `mascc worktree new`.
fn new(ctx: &RepoContext, db: &SqliteStore, p: &crate::args::Parsed, now: i64) -> crate::Result<i32> {
    let kind = p.str("kind").unwrap_or(GIT_WORKTREE);
    if kind == GIT_WORKTREE {
        let mut args: Vec<String> = vec!["new".into()];
        for k in ["task", "target", "dir"] {
            if let Some(v) = p.str(k) {
                args.push(format!("--{k}"));
                args.push(v.into());
            }
        }
        if p.flag("json") {
            args.push("--json".into());
        }
        args.extend(p.positionals.iter().cloned());
        return super::worktree::run(&args);
    }
    if kind != CLONE {
        eprintln!("mascc workspace new: this version of mascc can't make workspaces of kind {kind} (only {GIT_WORKTREE}, {CLONE} and {SANDBOX})");
        return Ok(1);
    }
    if p.positionals.len() > 1 {
        eprint!("mascc workspace new: one name at most\n\n{USAGE}");
        return Ok(1);
    }
    let here = locate(cwd(), &ctx.workspaces).map(|l| l.workspace_root).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let policy = match load_policy(Some(&here), &ctx.repo.common_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mascc workspace new: {e}");
            return Ok(2);
        }
    };
    let o = NewClone {
        name: p.positionals.first().map(String::as_str),
        target: p.str("target"),
        task: p.str("task"),
        dir: p.str("dir"),
        branch: p.str("branch"),
        from: p.str("from"),
        remote: p.str("remote"),
        session_id: None,
        origin: "mascc",
        now,
    };
    let (created, ws, remote) = match create_clone(ctx, Some(db), &policy, &o) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mascc workspace new: {e}");
            return Ok(1);
        }
    };
    if p.flag("json") {
        let mut v = created.to_json();
        v["id"] = json!(ws.id);
        v["kind"] = json!(ws.kind);
        v["machine"] = json!(ws.machine);
        v["remote"] = json!(remote);
        out(&format!("{}\n", mascc_stig_core::json::pretty(&v)));
    } else {
        let base: String = created.base.chars().take(10).collect();
        out(&format!(
            "clone {} of {remote}: branch {} at {} ({base}){}\n{}\n",
            ws.id,
            created.branch,
            created.target,
            if created.hooks.is_empty() { "" } else { ", hooks installed" },
            created.path
        ));
    }
    Ok(0)
}

/// `mascc workspace publish [--background]`: in a clone, push its current state (its work-in-progress ref) now; with
/// `--background`, be the clone's background process (its hooks start it) that serves their publish and fetch requests.
fn publish(p: &crate::args::Parsed) -> crate::Result<i32> {
    let Some(repo) = find_repo(cwd()) else {
        eprintln!("mascc workspace publish: not inside a git repository");
        return Ok(1);
    };
    // A clone joined to a coordinator on another machine: its background process is the forwarding process; a plain
    // publish also sends the events its hooks queued, and brings the news, waiting for both.
    if let Some(j) = mascc_stig_git::clone::joined::joined_at(&repo.workspace_root) {
        if p.flag("background") {
            mascc_stig_hooks::remote::forwarder(&j);
            return Ok(0);
        }
        let r = mascc_stig_hooks::remote::flush(&j);
        let d = mascc_stig_hooks::remote::Dir::of(&j);
        if p.flag("json") {
            let v = match &r {
                Ok(()) => json!({ "id": j.workspace.id, "published": true, "forwarded": d.acked(), "server": j.server() }),
                Err(e) => json!({ "id": j.workspace.id, "published": false, "reason": "failed", "error": e, "waiting": d.pending().len(), "server": j.server() }),
            };
            out(&format!("{}
", mascc_stig_core::json::stringify(&v)));
        } else {
            match &r {
                Ok(()) => out(&format!("published {} and sent its events to {} (up to {})\n", j.workspace.id, j.server(), d.acked())),
                Err(e) => eprintln!("mascc workspace publish: {e} ({} events wait)", d.pending().len()),
            }
        }
        return Ok(if r.is_ok() { 0 } else { 1 });
    }
    let Some(ws) = mascc_stig_git::kinds::here_at(&repo.workspace_root.to_string_lossy()) else {
        eprintln!("mascc workspace publish: {} is not a clone mascc knows (only clones publish their state)", repo.workspace_root.display());
        return Ok(1);
    };
    if p.flag("background") {
        // The clone's background process (started by its hooks): serve their requests, then end.
        if let Some(ctx) = mascc_stig_hooks::context::resolve_context(&repo.workspace_root).filter(|c| c.is_enabled()) {
            let policy = mascc_stig_core::policy::load_policy(Some(&repo.workspace_root), &ctx.repo.common_dir).ok();
            mascc_stig_hooks::workspace::background(&ctx, &ws, policy.as_ref());
        }
        return Ok(0);
    }
    let r = mascc_stig_git::clone::wip::publish_now(&ws);
    if matches!(r, mascc_stig_core::workspace::Published::Pushed { .. } | mascc_stig_core::workspace::Published::Unchanged) {
        // On one machine this process is the coordinator too: it takes the state in (the clone's branch among it).
        let _ = mascc_stig_git::kinds::content(&ws);
    }
    let (code, what) = match &r {
        mascc_stig_core::workspace::Published::Pushed { id } => (0, json!({ "published": true, "commit": id })),
        mascc_stig_core::workspace::Published::Unchanged => (0, json!({ "published": false, "reason": "unchanged" })),
        mascc_stig_core::workspace::Published::Failed(e) => (1, json!({ "published": false, "reason": "failed", "error": e })),
        other => (0, json!({ "published": false, "reason": format!("{other:?}") })),
    };
    if p.flag("json") {
        let mut v = what;
        v["id"] = json!(ws.id);
        out(&format!("{}\n", mascc_stig_core::json::stringify(&v)));
    } else {
        match &r {
            mascc_stig_core::workspace::Published::Pushed { id } => out(&format!("published {} as {}\n", ws.id, &id[..id.len().min(10)])),
            mascc_stig_core::workspace::Published::Unchanged => out(&format!("{} is unchanged since it was last published\n", ws.id)),
            mascc_stig_core::workspace::Published::Failed(e) => eprintln!("mascc workspace publish: {e}"),
            _ => {}
        }
    }
    Ok(code)
}

/// The harnesses `--agent` names (default claude-code), or the message for a wrong value.
fn agents_of(p: &crate::args::Parsed) -> Result<Vec<String>, String> {
    match p.str("agent").unwrap_or("claude-code") {
        "all" => Ok(vec!["claude-code".into(), "codex".into()]),
        "none" => Ok(vec![]),
        a if mascc_stig_core::types::AGENT_KINDS.contains(&a) => Ok(vec![a.to_string()]),
        other => Err(format!("--agent is claude-code, codex, all or none, not {other}")),
    }
}

/// Whether git finds the remote helper for `mascc::` URLs (`git-remote-mascc` on the PATH).
fn helper_on_path() -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("git-remote-mascc").is_file()))
}

/// `mascc workspace new --kind sandbox [<name>] --gateway <socket>`: a clone that reaches everything through the
/// gateway's socket (git through `mascc::<socket>`, mascc's calls through `unix:<socket>`), joined as the workspace of
/// kind sandbox the gateway names. In a real sandbox this is run inside it; on one machine (the local, simulated case)
/// anywhere, its directory by default `<main checkout>.sandboxes/<name>`.
fn new_sandbox(p: &crate::args::Parsed) -> crate::Result<i32> {
    let Some(gateway) = p.str("gateway").map(str::to_string).or_else(|| std::env::var("MASCC_GATEWAY").ok()).filter(|s| !s.trim().is_empty()) else {
        eprint!("mascc workspace new: a sandbox needs its gateway's socket: --gateway <path> (or MASCC_GATEWAY)\n\n{USAGE}");
        return Ok(2);
    };
    if p.positionals.len() > 1 {
        eprint!("mascc workspace new: one name at most\n\n{USAGE}");
        return Ok(2);
    }
    let agents = match agents_of(p) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mascc workspace new: {e}");
            return Ok(2);
        }
    };
    let gateway = mascc_stig_core::home::resolve(Path::new(gateway.trim()));
    let name = p.positionals.first().cloned();
    let dir = match (p.str("dir"), &name) {
        (Some(d), _) => mascc_stig_core::home::resolve(Path::new(d)),
        (None, Some(n)) => match find_repo(cwd()) {
            Some(r) => {
                let main = mascc_stig_git::gitinfo::main_root(&r).unwrap_or_else(|| r.workspace_root.clone());
                std::path::PathBuf::from(format!("{}.sandboxes", main.display())).join(n)
            }
            None => cwd().join(n),
        },
        (None, None) => {
            eprint!("mascc workspace new: name the sandbox's clone, or give --dir\n\n{USAGE}");
            return Ok(2);
        }
    };
    if !helper_on_path() {
        eprintln!("mascc workspace new: git needs the remote helper git-remote-mascc on the PATH for a sandbox's git (a link to the mascc binary: ln -s \"$(command -v mascc)\" <a directory on the PATH>/git-remote-mascc)");
        return Ok(1);
    }
    let g = gateway.to_string_lossy().into_owned();
    let o = mascc_stig_hooks::remote::JoinOptions {
        dir: dir.clone(),
        server: format!("unix:{g}"),
        remote: Some(format!("mascc::{g}")),
        branch: p.str("branch").map(str::to_string).or_else(|| name.clone()),
        from: p.str("from").map(str::to_string),
        token: None,
        ca: None,
        agents,
        kind: Some(SANDBOX.to_string()),
    };
    match mascc_stig_hooks::remote::join(&o) {
        Ok(c) => {
            if p.flag("json") {
                let v = json!({
                    "id": c.joined.workspace.id,
                    "kind": c.joined.workspace.kind,
                    "path": c.joined.root,
                    "machine": c.joined.workspace.machine,
                    "branch": c.branch,
                    "target": c.target,
                    "user": c.user,
                    "gateway": g,
                    "hooks": c.hooks,
                    "traced": mascc_stig_git::sandbox::tracer_available(),
                });
                out(&format!("{}\n", mascc_stig_core::json::pretty(&v)));
            } else {
                out(&format!(
                    "sandbox {} ({}) through the gateway {}: {} as {}, branch {}, landing on {}{}\n{}\n",
                    c.joined.workspace.machine,
                    c.joined.workspace.id,
                    g,
                    c.joined.workspace.machine,
                    c.user,
                    c.branch,
                    c.target,
                    if mascc_stig_git::sandbox::tracer_available() { ", shell calls traced" } else { "" },
                    c.joined.root.display()
                ));
            }
            Ok(0)
        }
        Err(e) => {
            eprintln!("mascc workspace new: {e}");
            Ok(1)
        }
    }
}

/// `mascc workspace join <dir> --server <host:port>`: make (with --remote) or take a clone of the shared remote on this
/// machine, and join it to the coordinator on another machine (spec/grpc.md "Workspaces on other machines").
fn join(p: &crate::args::Parsed) -> crate::Result<i32> {
    let Some(dir) = p.positionals.first() else {
        eprint!("mascc workspace join: name the clone's directory\n\n{USAGE}");
        return Ok(2);
    };
    let Some(server) = p.str("server").map(str::to_string).or_else(|| std::env::var("MASCC_SERVER").ok()).filter(|s| !s.trim().is_empty()) else {
        eprint!("mascc workspace join: name the coordinator: --server <host:port> (or MASCC_SERVER)\n\n{USAGE}");
        return Ok(2);
    };
    let agents = match agents_of(p) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mascc workspace join: {e}");
            return Ok(2);
        }
    };
    let o = mascc_stig_hooks::remote::JoinOptions {
        dir: std::path::PathBuf::from(dir),
        server,
        remote: p.str("remote").map(str::to_string),
        branch: p.str("branch").map(str::to_string),
        from: p.str("from").map(str::to_string),
        token: p.str("token").map(str::to_string).or_else(|| std::env::var("MASCC_TOKEN").ok()).filter(|t| !t.trim().is_empty()),
        ca: p.str("ca").map(std::path::PathBuf::from).or_else(|| std::env::var("MASCC_CA").ok().filter(|c| !c.trim().is_empty()).map(std::path::PathBuf::from)),
        agents,
        kind: None,
    };
    match mascc_stig_hooks::remote::join(&o) {
        Ok(c) => {
            if p.flag("json") {
                let v = json!({
                    "id": c.joined.workspace.id,
                    "kind": c.joined.workspace.kind,
                    "path": c.joined.root,
                    "machine": c.joined.workspace.machine,
                    "branch": c.branch,
                    "target": c.target,
                    "user": c.user,
                    "server": c.joined.server,
                    "hooks": c.hooks,
                });
                out(&format!("{}\n", mascc_stig_core::json::stringify(&v)));
            } else {
                out(&format!("joined {} ({}) to {} as {}: branch {}, landing on {}\n", c.joined.root.display(), c.joined.workspace.id, c.joined.server, c.user, c.branch, c.target));
            }
            Ok(0)
        }
        Err(e) => {
            eprintln!("mascc workspace join: {e}");
            Ok(1)
        }
    }
}

/// `mascc workspace remote [--remote <path or URL>] [--target <branch>]`: the repository's shared remote, which its
/// clones share (made now when it has none: by default a bare repository in the state directory, with the target
/// pushed to it). What a machine without the coordinator clones (`mascc workspace join --remote`).
fn remote(ctx: &RepoContext, db: &SqliteStore, p: &crate::args::Parsed) -> crate::Result<i32> {
    let policy = load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir)?;
    let setup = db.get_meta("target")?;
    let hints = TargetHints { configured: policy.target.as_deref(), setup: setup.as_deref(), ..Default::default() };
    let Some(target) = p.str("target").map(str::to_string).or_else(|| integration_target(&ctx.repo, &hints)) else {
        eprintln!("mascc workspace remote: no integration branch found (pass --target <branch>)");
        return Ok(1);
    };
    match mascc_stig_git::clone::create::shared_remote(&ctx.repo, &ctx.data_dir, p.str("remote"), &target) {
        Ok(r) => {
            // The remote has the target (pushed when it lacks it).
            let _ = mascc_stig_core::workspace::Target::tip(&mascc_stig_git::clone::remote::RemoteTarget::new(&ctx.repo.workspace_root, &r, &target));
            if p.flag("json") {
                out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "remote": r, "target": target }))));
            } else {
                out(&format!("{r}\n"));
            }
            Ok(0)
        }
        Err(e) => {
            eprintln!("mascc workspace remote: {e}");
            Ok(1)
        }
    }
}
