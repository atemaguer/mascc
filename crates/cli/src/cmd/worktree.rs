//! mascc worktree new | adopt: workspaces of kind `git-worktree` that mascc creates for
//! agents, or records when a harness created them. Listing, showing, removing and pruning work for every kind:
//! `mascc workspace` (cmd/workspace.rs).

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use mascc_stig_hooks::context::{cwd, require_enabled, resolve_context};
use mascc_stig_hooks::workspace::{adopt_workspace, create_workspace, NewWorkspace, CREATING_ENV};
use mascc_stig_core::policy::{default_policy, load_policy};
use mascc_stig_git::gitinfo::locate;
use mascc_stig_store::{SqliteStore, StoreOptions};
use serde_json::{json, Value};

const USAGE: &str = include_str!("../../help/worktree.txt");

fn opts() -> Vec<crate::args::Opt> {
    vec![string("task"), string("target"), string("dir"), flag("json"), flag("quiet")]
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
        Some("adopt") => return adopt(rest),
        Some("new") => {}
        Some(s) => {
            eprint!("mascc worktree: unknown subcommand '{s}'\n\n{USAGE}");
            return Ok(1);
        }
    }
    let p = match parse_cli("worktree new", rest, &opts(), USAGE, true) {
        Cli::Run(p) => p,
        Cli::Exit(c) => return Ok(c),
    };
    let Some((ctx, db)) = require_enabled()? else { return Ok(1) };
    let here = locate(cwd(), &ctx.workspaces).map(|l| l.workspace_root).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let policy = match load_policy(Some(&here), &ctx.repo.common_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mascc worktree new: {e}");
            return Ok(2);
        }
    };
    let now = mascc_stig_core::clock::now_ms();
    let json_out = p.flag("json");
    if p.positionals.len() > 1 {
        eprint!("mascc worktree new: one name at most\n\n{USAGE}");
        return Ok(1);
    }
    let o = NewWorkspace {
        name: p.positionals.first().map(String::as_str),
        task: p.str("task"),
        target: p.str("target"),
        dir: p.str("dir"),
        origin: "mascc",
        now,
        session_id: None,
    };
    // Not in a store transaction: git runs here, and the record is one write.
    let created = match create_workspace(&ctx, Some(&db), &policy, &o) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mascc worktree new: {e}");
            return Ok(1);
        }
    };
    if json_out {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&created.to_json())));
    } else {
        let base: String = created.base.chars().take(10).collect();
        out(&format!(
            "branch {} at {} ({base}){}\n{}\n",
            created.branch,
            created.target,
            if created.hooks.is_empty() { "" } else { ", hooks installed" },
            created.path
        ));
    }
    Ok(0)
}

/// `mascc worktree adopt`: from the post-checkout git hook, in a worktree git just created. Never fails git.
fn adopt(rest: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("worktree adopt", rest, &opts(), USAGE, false) {
        Cli::Run(p) => p,
        Cli::Exit(c) => return Ok(c),
    };
    let quiet = p.flag("quiet");
    if std::env::var_os(CREATING_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(0); // mascc is creating this worktree itself, and records it
    }
    let Some(ctx) = resolve_context(&cwd()).filter(|c| c.is_enabled()) else {
        if !quiet {
            eprintln!("mascc worktree adopt: mascc is not enabled here (run `mascc setup`)");
        }
        return Ok(if quiet { 0 } else { 1 });
    };
    let root = ctx.repo.workspace_root.clone();
    let policy = match load_policy(Some(&root), &ctx.repo.common_dir) {
        Ok(p) => p,
        Err(_) if quiet => default_policy(), // post-checkout hook remains non-blocking
        Err(e) => return Err(e.into()),
    };
    let r = (|| -> Result<(), String> {
        let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).map_err(|e| e.to_string())?;
        let a = adopt_workspace(&ctx, &db, &policy, &root, None, mascc_stig_core::clock::now_ms(), true)?;
        let root_s = root.to_string_lossy().into_owned();
        if p.flag("json") {
            let v = a.as_ref().map(|a| json!({ "path": root_s, "branch": a.row.branch, "base": a.row.base_commit, "target": a.row.target, "hooks": a.hooks }));
            out(&format!("{}\n", mascc_stig_core::json::stringify(&v.unwrap_or(Value::Null))));
        } else if !quiet {
            match a {
                Some(a) => out(&format!(
                    "adopted {root_s}{}{}\n",
                    a.row.target.as_ref().map(|t| format!(" (lands into {t})")).unwrap_or_default(),
                    if a.hooks.is_empty() { "" } else { ", hooks installed" }
                )),
                None => out(&format!("nothing to do: {root_s} is the main checkout or already known\n")),
            }
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(0),
        Err(e) => {
            if !quiet {
                eprintln!("mascc worktree adopt: {e}");
            }
            Ok(if quiet { 0 } else { 1 })
        }
    }
}
