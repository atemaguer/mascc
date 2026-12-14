//! mascc uninstall: remove mascc's hooks from the agents' settings, its blocks from the
//! git hooks, and Codex's sandbox block. Other settings and hooks are kept; the store is never deleted.

use super::out;
use super::setup::{parse_agent_arg, parse_scope_args};
use mascc_stig_hooks::codex_sandbox::{uninstall_codex_sandbox, SandboxChange};
use mascc_stig_hooks::context::{cwd, resolve_context};
use mascc_stig_hooks::settings::{installed_hooks, read_settings, remove_hooks, settings_paths, update_settings_file, SCOPES};
use mascc_stig_core::types::AGENT_KINDS;
use mascc_stig_git::githooks::{hooks_dir, uninstall_dirs, uninstall_git_hooks, HookChange};
use mascc_stig_git::git_worktree::files::{update_local_excludes, ExcludeKind};
use std::path::PathBuf;

const USAGE: &str = include_str!("../../help/uninstall.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        out(USAGE);
        return Ok(0);
    }
    let agent_given = args.iter().any(|a| a == "--agent" || a.starts_with("--agent="));
    let parsed = parse_agent_arg(args).and_then(|(agents, rest)| Ok((agents, parse_scope_args(&rest, &["--all", "--git-hooks"])?)));
    let (agents, opts) = match parsed {
        Ok((agents, opts)) => (if agent_given { agents.unwrap_or_default() } else { AGENT_KINDS.to_vec() }, opts),
        Err(e) => {
            eprint!("mascc uninstall: {e}\n\n{USAGE}");
            return Ok(1);
        }
    };
    let all = opts.flags.contains("--all");
    let scopes: Vec<&str> = if all { SCOPES.to_vec() } else { vec![opts.scope] };
    let ctx = resolve_context(&cwd());
    let repo = ctx.as_ref().map(|c| (c.workspaces.as_slice(), c.repo.workspace_root.as_path()));

    let mut failed = false;
    for scope in &scopes {
        if repo.is_none() && *scope != "user" {
            if all {
                continue; // outside a repo, --all means just the user scope
            }
            eprintln!("mascc: not inside a git repository");
            return Ok(1);
        }
        let mut files: Vec<(PathBuf, &str)> = vec![];
        for a in &agents {
            files.extend(settings_paths(scope, repo, a).map_err(crate::Error::Msg)?.into_iter().map(|f| (f, *a)));
        }
        for (file, agent) in files {
            // Without --agent, other agents' files are only mentioned when they exist (no noise for unused agents).
            if !agent_given && agent != "claude-code" && !file.exists() {
                continue;
            }
            let r = (|| -> Result<bool, String> {
                let current = read_settings(&file)?;
                if installed_hooks(&current.settings).0.is_empty() {
                    return Ok(false);
                }
                update_settings_file(&file, remove_hooks, opts.dry_run)?;
                Ok(true)
            })();
            match r {
                Ok(false) => out(&format!("not installed: {}\n", file.display())),
                Ok(true) => out(&format!("{}: {}\n", if opts.dry_run { "would remove" } else { "removed" }, file.display())),
                Err(e) => {
                    failed = true;
                    eprintln!("error: {}: {e}", file.display());
                }
            }
        }
    }

    // Codex's sandbox block is per workspace whatever the scope of the hooks.
    if let Some(ctx) = &ctx {
        if agents.contains(&"codex") {
            let roots: Vec<PathBuf> = if ctx.workspaces.is_empty() { vec![ctx.repo.workspace_root.clone()] } else { ctx.workspaces.clone() };
            for root in roots {
                match uninstall_codex_sandbox(&root, opts.dry_run) {
                    Ok(r) if r.change == SandboxChange::Absent => {}
                    Ok(r) => out(&format!(
                        "{}: the sandbox block in {}{}\n",
                        if opts.dry_run { "would remove" } else { "removed" },
                        r.file.display(),
                        if r.change == SandboxChange::Deleted { " (the file was only that)" } else { "" }
                    )),
                    Err(e) => {
                        failed = true;
                        eprintln!("error: {}/.codex/config.toml: {e}", root.display());
                    }
                }
            }
        }
        // The lines setup added to the local exclude, and only those (marked): the hook and config files of the agents
        // uninstalled, and the default policy's when every agent's local hooks are (the file itself is kept).
        if !opts.dry_run && !failed {
            let mut removed = if scopes.contains(&"local") {
                update_local_excludes(&ctx.repo.common_dir, &[], &agents, true, &[ExcludeKind::Hooks, ExcludeKind::Config])?
            } else if agents.contains(&"codex") {
                update_local_excludes(&ctx.repo.common_dir, &[], &["codex"], true, &[ExcludeKind::Config])?
            } else {
                vec![]
            };
            if agents.len() == AGENT_KINDS.len() && scopes.contains(&"local") {
                removed.extend(update_local_excludes(&ctx.repo.common_dir, &[], &[], true, &[ExcludeKind::Policy])?);
            }
            if !removed.is_empty() {
                let rels: Vec<&str> = removed.iter().map(|r| r.rel).collect();
                out(&format!("removed from {}: {}\n", ctx.repo.common_dir.join("info").join("exclude").display(), rels.join(", ")));
            }
        }
    }

    let plain = !agent_given && !args.iter().any(|a| a == "--scope" || a.starts_with("--scope="));
    let git_hooks = opts.flags.contains("--git-hooks");
    if git_hooks || (plain && ctx.is_some()) {
        let Some(ctx) = &ctx else {
            eprintln!("mascc: not inside a git repository");
            return Ok(1);
        };
        let hd = hooks_dir(&ctx.repo.workspace_root, &ctx.repo.common_dir);
        // The clones on this machine have hooks of their own (`mascc workspace new --kind clone` copied them).
        let clones = ctx.clones.iter().filter_map(|(root, _)| mascc_stig_git::githooks::clone_hooks_dir(root, hd.hooks_path.as_deref()).ok().flatten());
        for dir in uninstall_dirs(&hd, &ctx.repo.common_dir).into_iter().chain(clones) {
            match uninstall_git_hooks(&dir, opts.dry_run) {
                Ok(results) => {
                    for r in results {
                        if r.change == HookChange::Absent {
                            if git_hooks {
                                out(&format!("not installed: {}\n", r.file.display()));
                            }
                            continue;
                        }
                        let verb = match (r.change == HookChange::Deleted, opts.dry_run) {
                            (true, true) => "would delete",
                            (true, false) => "deleted",
                            (false, true) => "would remove",
                            (false, false) => "removed",
                        };
                        out(&format!("{verb}: {}\n", r.file.display()));
                    }
                }
                Err(e) => {
                    failed = true;
                    eprintln!("error: git hooks in {}: {e}", dir.display());
                }
            }
        }
    }
    Ok(if failed { 1 } else { 0 })
}
