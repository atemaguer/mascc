//! mascc setup: enable mascc for a repository and install what it needs, once: the agent
//! hooks of the harnesses found, Codex's sandbox block, the git hooks, a default policy.

use super::out;
use mascc_stig_hooks::codex_sandbox::{git_write_dirs, install_codex_sandbox, sandbox_block, user_writable_roots, SandboxChange};
use mascc_stig_hooks::context::{cwd, init_store, resolve_context, RepoContext};
use mascc_stig_hooks::settings::{build_hooks, current_exe, hook_command, hook_file, merge_hooks, settings_paths, update_settings_file, SCOPES};
use mascc_stig_hooks::workspace::main_root;
use mascc_stig_core::types::AGENT_KINDS;
use mascc_stig_git::githooks::{hooks_dir, install_git_hooks, HookChange, HookFileResult, InstallOpts};
use mascc_stig_git::git_worktree::files::{update_local_excludes, ExcludeKind, ExcludeResult, ExcludeState, POLICY_FILE};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const USAGE: &str = include_str!("../../help/setup.txt");

/// `--scope`, `--dry-run` and the boolean flags of setup and uninstall.
pub struct ScopeArgs {
    pub scope: &'static str,
    pub dry_run: bool,
    pub flags: HashSet<String>,
}

/// Parse `--scope X` / `--scope=X`, `--dry-run`, and the `allowed` flags. Err on anything else.
pub fn parse_scope_args(args: &[String], allowed: &[&str]) -> Result<ScopeArgs, String> {
    let mut o = ScopeArgs { scope: "local", dry_run: false, flags: HashSet::new() };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--scope" || a.starts_with("--scope=") {
            let v = if a == "--scope" {
                i += 1;
                args.get(i).map(String::as_str)
            } else {
                Some(&a["--scope=".len()..])
            };
            o.scope = v.and_then(|v| SCOPES.iter().find(|s| **s == v).copied()).ok_or_else(|| format!("--scope must be one of {}", SCOPES.join(", ")))?;
        } else if a == "--dry-run" {
            o.dry_run = true;
        } else if allowed.contains(&a.as_str()) {
            o.flags.insert(a.clone());
        } else {
            return Err(format!("unknown option '{a}'"));
        }
        i += 1;
    }
    Ok(o)
}

/// `--agent X` / `--agent=X` (claude-code | codex | all), removed from args. None: not given.
pub fn parse_agent_arg(args: &[String]) -> Result<(Option<Vec<&'static str>>, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut value: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--agent" {
            i += 1;
            value = Some(args.get(i).cloned().unwrap_or_default());
        } else if let Some(v) = a.strip_prefix("--agent=") {
            value = Some(v.to_string());
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    let Some(v) = value else { return Ok((None, rest)) };
    if v == "all" {
        return Ok((Some(AGENT_KINDS.to_vec()), rest));
    }
    match AGENT_KINDS.iter().find(|k| **k == v) {
        Some(k) => Ok((Some(vec![k]), rest)),
        None => Err(format!("--agent must be one of {}, all", AGENT_KINDS.join(", "))),
    }
}

fn is_executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn env_or_home(var: &str, dir: &str) -> PathBuf {
    match std::env::var(var).ok().filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => PathBuf::from(std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/".into())).join(dir),
    }
}

/// Which harnesses are installed: a config directory in HOME, or the program on the PATH.
pub fn detect_agents() -> Vec<&'static str> {
    let path = std::env::var("PATH").unwrap_or_default();
    let on_path = |prog: &str| path.split(':').any(|d| !d.is_empty() && is_executable(&Path::new(d).join(prog)));
    let mut found = vec![];
    if env_or_home("CLAUDE_CONFIG_DIR", ".claude").exists() || on_path("claude") {
        found.push("claude-code");
    }
    if env_or_home("CODEX_HOME", ".codex").exists() || on_path("codex") {
        found.push("codex");
    }
    found
}

fn name(agent: &str) -> &'static str {
    if agent == "codex" {
        "Codex"
    } else {
        "Claude Code"
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        out(USAGE);
        return Ok(0);
    }
    let agent_given = args.iter().any(|a| a == "--agent" || a.starts_with("--agent="));
    let (store_arg, args) = match parse_value_arg(args, "--store")
        .and_then(|(s, rest)| parse_value_arg(&rest, "--remote-id").map(|(r, rest)| ((s, r), rest)))
        .and_then(|(sr, rest)| parse_value_arg(&rest, "--target").map(|(t, rest)| ((sr, t), rest)))
    {
        Ok(x) => x,
        Err(e) => {
            eprint!("mascc setup: {e}\n\n{USAGE}");
            return Ok(1);
        }
    };
    let (((store_arg, remote_id), target_arg), args) = (store_arg, &args[..]);
    if target_arg.is_some() && args.iter().any(|a| a == "--print") {
        eprint!("mascc setup: --target records the repository's integration branch, so it cannot be used with --print\n\n{USAGE}");
        return Ok(1);
    }
    let parsed = (|| {
        let (agents, rest) = parse_agent_arg(args)?;
        let (landing, rest) = parse_landing_arg(&rest)?;
        let opts = parse_scope_args(
            &rest,
            &["--print", "--git-hooks", "--force", "--workspaces", "--no-hooks", "--no-workspaces", "--no-git-hooks", "--no-policy", "--verbose", "--pre-push"],
        )?;
        let f = |x: &str| opts.flags.contains(x);
        if f("--no-hooks") && (f("--print") || f("--workspaces")) {
            return Err("--no-hooks installs no agent hooks, so it cannot be used with --print or --workspaces".to_string());
        }
        if f("--workspaces") && f("--no-workspaces") {
            return Err("--workspaces and --no-workspaces contradict each other".into());
        }
        if f("--git-hooks") && f("--no-git-hooks") {
            return Err("--git-hooks and --no-git-hooks contradict each other".into());
        }
        if landing.is_some() && f("--print") {
            return Err("--landing sets the repository's policy, so it cannot be used with --print".to_string());
        }
        Ok((agents.unwrap_or_else(|| vec!["claude-code"]), opts, landing))
    })();
    let (mut agents, opts, landing) = match parsed {
        Ok(p) => p,
        Err(e) => {
            eprint!("mascc setup: {e}\n\n{USAGE}");
            return Ok(1);
        }
    };
    let flag = |f: &str| opts.flags.contains(f);
    let exe = current_exe();

    if flag("--print") {
        if agents.contains(&"codex") {
            eprint!("{}", codex_sandbox_note());
        }
        let hooks_of = |a: &str| {
            let mut m = Map::new();
            m.insert("hooks".into(), Value::Object(build_hooks(&hook_command(&exe, a), a, flag("--workspaces"))));
            Value::Object(m)
        };
        let v = if agents.len() == 1 { hooks_of(agents[0]) } else { Value::Object(agents.iter().map(|a| (a.to_string(), hooks_of(a))).collect()) };
        out(&format!("{}\n", mascc_stig_core::json::pretty(&v)));
        return Ok(0);
    }

    let Some(mut ctx) = resolve_context(&cwd()) else {
        eprintln!("mascc: not inside a git repository");
        return Ok(1);
    };
    // A shared store (`--store`, `MASCC_STORE`): mascc writes nothing into the repository: no hooks, no policy file, no
    // exclude lines (spec/distributed.md "A store shared by several repositories").
    let shared = store_arg.is_some() || mascc_stig_core::home::shared_store().is_some();
    if shared && (flag("--git-hooks") || flag("--pre-push") || agent_given || flag("--workspaces")) {
        eprintln!("mascc setup: with a shared store (--store, MASCC_STORE) mascc writes nothing into the repository: no hooks (--agent, --git-hooks, --pre-push, --workspaces)");
        return Ok(1);
    }
    if let Some(dir) = &store_arg {
        match link_store(&ctx, Path::new(dir), opts.dry_run) {
            Ok(d) => {
                ctx.data_dir = d.clone();
                ctx.db_path = d.join("state.db");
            }
            Err(e) => {
                eprintln!("mascc setup: --store: {e}");
                return Ok(1);
            }
        }
    }
    let no_hooks = flag("--no-hooks") || shared;
    let detected = if agent_given || no_hooks { vec![] } else { detect_agents() };
    if !agent_given && !no_hooks {
        agents = if detected.is_empty() { vec!["claude-code"] } else { detected.clone() };
    }
    // The workspace hooks are on, except at user scope (they would replace Claude Code's workspaces in every repository).
    let workspaces = flag("--workspaces") || (!flag("--no-workspaces") && opts.scope != "user");
    let mut targets: Vec<(PathBuf, &str)> = vec![];
    if !no_hooks {
        for a in &agents {
            let paths = settings_paths(opts.scope, Some((&ctx.workspaces, &ctx.repo.workspace_root)), a).map_err(crate::Error::Msg)?;
            targets.extend(paths.into_iter().map(|p| (p, *a)));
        }
    }
    let verbose = flag("--verbose") || opts.dry_run;
    let say = |l: &str| out(&format!("{l}\n"));
    let detail = |l: &str| {
        if verbose {
            out(&format!("  {l}\n"));
        }
    };

    // Git hooks: on unless --no-git-hooks (or --no-hooks without --git-hooks). Under core.hooksPath only with --force.
    let mut git_hooks_dir: Option<PathBuf> = None;
    let mut git_hooks_skipped: Option<String> = None;
    if flag("--git-hooks") || (!no_hooks && !flag("--no-git-hooks")) {
        let hd = hooks_dir(&ctx.repo.workspace_root, &ctx.repo.common_dir);
        match &hd.hooks_path {
            Some(hp) if !flag("--force") => {
                if flag("--git-hooks") {
                    eprint!(
                        "mascc setup: core.hooksPath is set ({}), so git ignores {}/hooks.\nThat directory is probably managed by another tool (husky, lefthook, …); add the mascc block there\nyourself, or pass --force to write into it.\n",
                        hp.display(),
                        ctx.repo.common_dir.display()
                    );
                    return Ok(1);
                }
                git_hooks_skipped = Some(format!("core.hooksPath is set ({}); add them with --force, or by hand", hp.display()));
            }
            _ => git_hooks_dir = Some(hd.dir.clone()),
        }
    }

    // The files setup writes into the workspaces go into the repository's local exclude (shared by every worktree), so
    // that they don't show as untracked files an agent could commit; not those git tracks or the repository ignores.
    let ws_roots: Vec<PathBuf> = if ctx.workspaces.is_empty() { vec![ctx.repo.workspace_root.clone()] } else { ctx.workspaces.clone() };
    let ws_refs: Vec<&Path> = ws_roots.iter().map(PathBuf::as_path).collect();
    let mut excluded: Vec<ExcludeResult> = vec![];
    let mut target_line: Option<String> = None;
    if opts.dry_run {
        if let Some(t) = &target_arg {
            target_line = Some(format!("Integration branch: would record {t}."));
        }
    } else {
        let db = init_store(&mut ctx)?;
        match record_target(&ctx, &db, target_arg.as_deref()) {
            Ok(line) => target_line = Some(line),
            Err(e) => {
                eprintln!("mascc setup: --target: {e}");
                return Ok(1);
            }
        }
        if shared || remote_id.is_some() {
            let host = mascc_stig_store::log::store_host(&db)?;
            let explicit = remote_id.clone().or_else(mascc_stig_hooks::sync::env_remote_id);
            let policy = mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::default_policy());
            match mascc_stig_hooks::sync::check_identity(&ctx, explicit.as_deref(), &policy.sync.remote, &host) {
                Ok(id) => say(&format!("Store: {} syncs as host {host} with the remote {id}.", ctx.data_dir.display())),
                Err(e) => {
                    eprintln!("mascc setup: {e}");
                    return Ok(1);
                }
            }
        }
        drop(db);
        if opts.scope == "local" && !targets.is_empty() {
            excluded.extend(update_local_excludes(&ctx.repo.common_dir, &ws_refs, &agents, false, &[ExcludeKind::Hooks, ExcludeKind::Config])?);
        }
    }
    let main = main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    say(&format!(
        "{} for {} (its data: {}).",
        if opts.dry_run { "mascc would be enabled" } else { "mascc is enabled" },
        main.display(),
        ctx.data_dir.display()
    ));
    if !agent_given && !no_hooks {
        if detected.is_empty() {
            say("Found neither Claude Code nor Codex; installing the Claude Code hooks (use --agent codex for Codex).");
        } else {
            say(&format!("Found {}.", detected.iter().map(|a| name(a)).collect::<Vec<_>>().join(" and ")));
        }
    }

    let mut failed = false;
    for agent in &agents {
        let files: Vec<&PathBuf> = targets.iter().filter(|(_, a)| a == agent).map(|(f, _)| f).collect();
        if files.is_empty() {
            continue;
        }
        let (mut changed, mut _same) = (0, 0);
        let command = hook_command(&exe, agent);
        for file in &files {
            let wt = if *agent == "claude-code" { Some(workspaces) } else { None };
            match update_settings_file(file, |s| merge_hooks(s, &command, agent, wt), opts.dry_run) {
                Ok(c) => {
                    if c {
                        changed += 1;
                    } else {
                        _same += 1;
                    }
                    detail(&format!("{}: {}", if c { if opts.dry_run { "would install" } else { "installed" } } else { "already up to date" }, file.display()));
                }
                Err(e) => {
                    failed = true;
                    eprintln!("error: {}: {e}", file.display());
                }
            }
        }
        let where_ = if opts.scope == "local" {
            format!("{} ({})", plural(files.len(), "workspace"), hook_file(agent))
        } else {
            files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")
        };
        let state = if changed > 0 { format!("{} in", if opts.dry_run { "would install" } else { "installed" }) } else { "already up to date in".into() };
        let extra = if *agent == "claude-code" && workspaces { ", with the workspace hooks" } else { "" };
        let trust = if *agent == "codex" && changed > 0 && !opts.dry_run { " Codex runs new hooks only after you trust them: open /hooks in Codex." } else { "" };
        say(&format!("{}: hooks {state} {where_}{extra}.{trust}", name(agent)));
    }

    // Codex: let git write its own data (merge, commit, rebase) in each workspace under the workspace-write sandbox.
    if targets.iter().any(|(_, a)| *a == "codex") {
        if opts.scope != "local" && !opts.dry_run {
            excluded.extend(update_local_excludes(&ctx.repo.common_dir, &ws_refs, &["codex"], false, &[ExcludeKind::Config])?);
        }
        let (mut written, mut same) = (0, 0);
        for root in &ws_roots {
            match install_codex_sandbox(root, opts.dry_run) {
                Ok(r) if r.change == SandboxChange::Skipped => say(&format!("Codex: did not change {}: {}.", r.file.display(), r.reason.unwrap_or_default())),
                Ok(r) => {
                    let w = r.change == SandboxChange::Written;
                    if w {
                        written += 1;
                    } else {
                        same += 1;
                    }
                    detail(&format!("{}: {}", if w { if opts.dry_run { "would write" } else { "wrote" } } else { "already up to date" }, r.file.display()));
                }
                Err(e) => {
                    failed = true;
                    eprintln!("error: {}: {e}", root.join(".codex").join("config.toml").display());
                }
            }
        }
        if written + same > 0 {
            say(&format!(
                "Codex: git may write its data under the workspace-write sandbox: {} in {} (.codex/config.toml, sandbox_workspace_write.writable_roots). Codex applies a project's .codex/config.toml only when you trust the project: trust this repository when Codex asks.",
                if written > 0 { if opts.dry_run { "would add" } else { "added" } } else { "already there" },
                plural(written + same, "workspace")
            ));
        }
    }

    // The outer level (opt-in): publish the branch's summary when it is pushed.
    if flag("--pre-push") {
        let hd = hooks_dir(&ctx.repo.workspace_root, &ctx.repo.common_dir);
        match mascc_stig_git::githooks::install_push_hook(&hd.dir, opts.dry_run, None) {
            Ok(r) if r.change == HookChange::Skipped => {
                failed = true;
                eprintln!("error: {}: {}", r.file.display(), r.reason.clone().unwrap_or_default());
            }
            Ok(r) => say(&format!("Pre-push hook: {} ({}): `git push` publishes the branch's summary.", git_hook_verb(&r, opts.dry_run), r.file.display())),
            Err(e) => {
                failed = true;
                eprintln!("error: pre-push hook: {e}");
            }
        }
    }
    if let Some(dir) = &git_hooks_dir {
        let o = InstallOpts { dry_run: opts.dry_run, invocation: None, checkout: !flag("--no-git-hooks") && !no_hooks };
        match install_git_hooks(dir, &o) {
            Ok(results) => {
                for r in &results {
                    if r.change == HookChange::Skipped {
                        failed = true;
                        eprintln!("error: {}: {}", r.file.display(), r.reason.clone().unwrap_or_default());
                    } else {
                        detail(&format!("{}: {}", git_hook_verb(r, opts.dry_run), r.file.display()));
                    }
                }
                let ok: Vec<&HookFileResult> = results.iter().filter(|r| r.change != HookChange::Skipped).collect();
                let changed = ok.iter().any(|r| r.change != HookChange::Unchanged);
                if !ok.is_empty() {
                    let names: Vec<String> = ok.iter().map(|r| r.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()).collect();
                    say(&format!(
                        "Git hooks: {} ({}).",
                        if changed { if opts.dry_run { "would install" } else { "installed" } } else { "already up to date" },
                        names.join(", ")
                    ));
                }
                // The clones on this machine have git directories of their own: each gets the same blocks.
                if !opts.dry_run {
                    let given: usize = ctx.clones.iter().filter(|(root, _)| !mascc_stig_hooks::workspace::copy_git_hooks(&ctx, root).is_empty()).count();
                    if given > 0 {
                        say(&format!("Git hooks: also in {}.", plural(given, "clone")));
                    }
                }
            }
            Err(e) => {
                failed = true;
                eprintln!("error: git hooks: {e}");
            }
        }
    } else if let Some(s) = &git_hooks_skipped {
        say(&format!("Git hooks: skipped: {s}."));
    }

    if !no_hooks && !flag("--no-policy") {
        if let Some((p, ours)) = write_default_policy(&ctx, opts.dry_run) {
            say(&format!("Policy: {p}."));
            if ours && !opts.dry_run {
                let main = main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
                excluded.extend(update_local_excludes(&ctx.repo.common_dir, &[main.as_path()], &[], false, &[ExcludeKind::Policy])?);
            }
        }
    }

    // The landing mode: set when asked (the local policy), and said in any case, with what it means.
    if let Some(mode) = landing {
        match set_local_landing(&ctx, mode, opts.dry_run) {
            Ok(line) => say(&line),
            Err(e) => {
                failed = true;
                eprintln!("error: --landing: {e}");
            }
        }
    }
    if let Some(line) = &target_line {
        say(line);
    }
    say(&landing_line(&ctx, opts.dry_run.then_some(landing).flatten()));
    if !opts.dry_run {
        let summary = super::policy::repository_summary(&ctx);
        if !summary.is_empty() { say(summary.trim_end()); }
    }
    if let Some(line) = exclude_line(&excluded, &ctx.repo.common_dir.join("info").join("exclude")) {
        say(&line);
    }

    if !opts.dry_run && !targets.is_empty() {
        if opts.scope == "local" && git_hooks_dir.is_none() {
            say("Note: without the git hooks, a workspace created later gets its hooks when mascc creates it (`mascc worktree new`, the workspace hooks); otherwise run `mascc setup` again.");
        } else if opts.scope == "project" {
            let files: Vec<&str> = agents.iter().map(|a| if *a == "codex" { ".codex/hooks.json" } else { ".claude/settings.json" }).collect();
            say(&format!(
                "Note: {} {} tracked; commit to share the hooks with other workspaces and clones.",
                files.join(" and "),
                if agents.len() > 1 { "are" } else { "is" }
            ));
        }
    }
    if !failed && !opts.dry_run {
        say(if no_hooks { "Done." } else { "Done. Start your agents as usual." });
    }
    Ok(if failed { 1 } else { 0 })
}

/// The integration branch, recorded in the store (`meta` `target`) so that it never follows the branch a checkout
/// happens to have checked out: `--target` when given (a branch of the repository), else the one recorded already, else
/// the repository's default branch now (the remote's `origin/HEAD`, else main, else master; with none of them, the
/// main checkout's branch). The policy's `target` still wins. Returns setup's line about it.
fn record_target(ctx: &RepoContext, db: &mascc_stig_store::SqliteStore, given: Option<&str>) -> Result<String, String> {
    use mascc_stig_store::Store;
    let root = main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let recorded = db.get_meta("target").map_err(|e| e.to_string())?;
    let (target, how) = match given {
        Some(t) => {
            if mascc_stig_git::git::rev_parse(&root, &format!("refs/heads/{t}")).is_none() {
                return Err(format!("this repository has no branch {t}"));
            }
            let how = if recorded.as_deref() == Some(t) { "already recorded" } else { "recorded now" };
            (Some(t.to_string()), how)
        }
        None => match recorded.clone() {
            Some(t) => (Some(t), "recorded by an earlier setup"),
            None => {
                let t = mascc_stig_git::git::default_target(&root, None).or_else(|| mascc_stig_git::target::main_workspace_branch(&ctx.repo));
                (t, "the repository's default branch, recorded now")
            }
        },
    };
    if let Some(t) = &target {
        if recorded.as_deref() != Some(t.as_str()) {
            db.set_meta("target", Some(t)).map_err(|e| e.to_string())?;
        }
    }
    let policy = mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).ok().and_then(|p| p.target);
    let change = "change it with `mascc setup --target <branch>`";
    Ok(match (policy, target) {
        (Some(p), Some(t)) if p != t => format!("Integration branch: {p} (the policy's target; setup recorded {t}): work lands there, whatever branch a checkout has checked out."),
        (Some(p), _) => format!("Integration branch: {p} (the policy's target): work lands there, whatever branch a checkout has checked out."),
        (None, Some(t)) => format!("Integration branch: {t} ({how}): work lands there, whatever branch a checkout has checked out; {change}."),
        (None, None) => format!("Integration branch: none yet (the repository has no branch); {change} once it has one."),
    })
}

/// `<name> <value>` / `<name>=<value>`: the value, and the other arguments.
fn parse_value_arg(args: &[String], name: &str) -> Result<(Option<String>, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut value = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == name {
            i += 1;
            match args.get(i).filter(|v| !v.is_empty() && !v.starts_with("--")) {
                Some(v) => value = Some(v.clone()),
                None => return Err(format!("{name} takes a value")),
            }
        } else if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            value = Some(v.to_string());
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    Ok((value, rest))
}

/// `--store <dir>`: this repository's state directory becomes a link to the shared store `<dir>` (made if missing), so
/// that every repository linked to it shares one store and syncs as one host. Refused when the repository has a store
/// of its own already, or one linked elsewhere, or `MASCC_STORE` names another.
fn link_store(ctx: &mascc_stig_hooks::context::RepoContext, dir: &Path, dry_run: bool) -> Result<PathBuf, String> {
    let dir = mascc_stig_core::home::resolve(dir);
    if let Some(env) = mascc_stig_core::home::shared_store().filter(|e| *e != dir) {
        return Err(format!("MASCC_STORE names another store ({})", env.display()));
    }
    let link = mascc_stig_core::home::mascc_home().join("repos").join(mascc_stig_core::home::repo_key(&ctx.repo.common_dir));
    match std::fs::symlink_metadata(&link) {
        Ok(m) if m.file_type().is_symlink() => {
            let to = std::fs::read_link(&link).map(|t| mascc_stig_core::home::resolve(&link.parent().unwrap_or(Path::new("/")).join(t))).map_err(|e| e.to_string())?;
            if to != dir {
                return Err(format!("this repository already uses the store {}", to.display()));
            }
        }
        Ok(_) => return Err(format!("this repository has a store of its own ({}): a repository joins a shared store before it has one", link.display())),
        Err(_) if dry_run => {}
        Err(_) => {
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            std::fs::create_dir_all(link.parent().unwrap_or(Path::new("/"))).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(&dir, &link).map_err(|e| format!("{}: {e}", link.display()))?;
        }
    }
    Ok(dir)
}

/// The landing modes (`automation.landing`).
pub const LANDING_MODES: &[&str] = &["on-done", "on-turn", "auto", "manual"];

/// `--landing <mode>` / `--landing=<mode>`: the mode, and the other arguments.
pub fn parse_landing_arg(args: &[String]) -> Result<(Option<&'static str>, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut value: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--landing" {
            i += 1;
            value = Some(args.get(i).cloned().unwrap_or_default());
        } else if let Some(v) = a.strip_prefix("--landing=") {
            value = Some(v.to_string());
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    match value {
        None => Ok((None, rest)),
        Some(v) => match LANDING_MODES.iter().find(|m| **m == v) {
            Some(m) => Ok((Some(m), rest)),
            None => Err(format!("--landing must be one of {}", LANDING_MODES.join(", "))),
        },
    }
}

/// What a landing mode means, in one sentence (`mascc setup` says it).
pub fn landing_meaning(mode: &str) -> &'static str {
    match mode {
        "on-done" => "committed work lands when its session ends; for a coordinator who lands, set automation.landing: manual (`mascc setup --landing manual`)",
        "on-turn" => "committed work lands at the end of each turn of its agent; for a coordinator who lands, set automation.landing: manual (`mascc setup --landing manual`)",
        "auto" => "committed work lands as soon as mascc finds it ready, at the agent's boundaries; for a coordinator who lands, set automation.landing: manual (`mascc setup --landing manual`)",
        _ => "nothing lands until you (or your harness) run `mascc land` or the SDK's commit(); mascc tells the agents whether their committed work would land",
    }
}

/// `Landing: <mode> (<where it comes from>): <what it means>.` for the repository's effective policy (`planned`: the
/// mode a dry run would set).
fn landing_line(ctx: &RepoContext, planned: Option<&str>) -> String {
    let root = main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let policy = mascc_stig_core::policy::load_policy(Some(&root), &ctx.repo.common_dir);
    let (mode, from) = match (&policy, planned) {
        (_, Some(m)) => (m.to_string(), "the local policy, once set".to_string()),
        (Ok(p), None) => {
            let local = mascc_stig_core::policy::local_policy_path(&ctx.repo.common_dir);
            let local_sets = std::fs::read_to_string(&local).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).is_some_and(|v| v["automation"]["landing"].is_string());
            let from = if local_sets {
                "the local policy".to_string()
            } else if p.source.is_some() && p.automation.landing != mascc_stig_core::policy::default_policy().automation.landing {
                ".mascc/policy.json".to_string()
            } else {
                "the default".to_string()
            };
            (p.automation.landing.to_string(), from)
        }
        (Err(e), None) => return format!("Landing: the policy doesn't load ({e}), so mascc uses its default: on-done: {}.", landing_meaning("on-done")),
    };
    format!("Landing: {mode} ({from}): {}.", landing_meaning(&mode))
}

/// Set `automation.landing` in the local policy (made if missing; its other settings kept). The line to say.
fn set_local_landing(ctx: &RepoContext, mode: &str, dry_run: bool) -> Result<String, String> {
    let file = mascc_stig_core::policy::local_policy_path(&ctx.repo.common_dir);
    let mut doc = match std::fs::read_to_string(&file) {
        Ok(t) => serde_json::from_str::<Value>(&t).map_err(|e| format!("{} is not JSON ({e}): fix it, or set automation.landing there yourself", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({ "version": 1 }),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let Some(o) = doc.as_object_mut() else { return Err(format!("{} is not a JSON object", file.display())) };
    let automation = o.entry("automation").or_insert_with(|| serde_json::json!({}));
    let Some(a) = automation.as_object_mut() else { return Err(format!("{}: automation is not an object", file.display())) };
    let before = a.get("landing").and_then(Value::as_str).map(str::to_string);
    if before.as_deref() == Some(mode) {
        return Ok(format!("Local policy: automation.landing is already {mode} ({}).", file.display()));
    }
    a.insert("landing".into(), Value::from(mode));
    mascc_stig_core::policy::validate_policy(&doc, &file.to_string_lossy()).map_err(|e| e.to_string())?;
    if dry_run {
        return Ok(format!("Local policy: would set automation.landing: {mode} in {}.", file.display()));
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&file, format!("{}\n", mascc_stig_core::json::pretty(&doc))).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(format!("Local policy: set automation.landing: {mode} in {} (it wins over .mascc/policy.json; not committed).", file.display()))
}

/// For --print (on stderr: stdout is the hooks JSON): the sandbox block setup writes into each workspace for Codex.
fn codex_sandbox_note() -> String {
    let dirs = resolve_context(&cwd()).map(|c| git_write_dirs(&c.repo.workspace_root)).unwrap_or_default();
    let mut roots: Vec<String> = if dirs.is_empty() { vec!["<git common dir>".into(), "<workspace git dir>".into()] } else { dirs };
    for r in user_writable_roots() {
        if !roots.contains(&r) {
            roots.push(r);
        }
    }
    format!(
        "# Codex: mascc setup also writes this into each workspace's .codex/config.toml, so that git can merge and commit\n# under the workspace-write sandbox (Codex applies it once you trust the project):\n{}",
        sandbox_block(&roots)
    )
}

/// The policy `mascc setup` writes when the repository has none: the built-in defaults, with a short explanation.
pub fn default_policy_text() -> String {
    let doc = serde_json::json!({
        "$comment": [
            "mascc policy, written by `mascc setup` with the default values. Commit it to share it with every workspace.",
            "Every setting: docs/configuration.md in mascc, or `mascc policy init` in an empty directory for an example.",
            "automation.landing: on-done (land committed work when the session in its workspace ends) | manual | auto.",
            "workspaces.shared: warn (a second session in the same checkout works there, with warnings) | steer (it gets",
            "  its own workspace). default_action: warn | record | deny (one writer at a time) | ask.",
            "isolation: serializable (every anomaly blocks) | snapshot | read-committed; rules: per finding rule,",
            "  \"error\" (blocks) | \"warn\" | \"off\", overriding the preset."
        ],
        "version": 1,
        "isolation": "serializable",
        "default_action": "warn",
        "warn": { "enabled": true, "relevance": "auto" },
        "landing": { "checks": [] },
        "workspaces": { "shared": "warn" },
        "automation": { "boundaries": "assisted", "landing": "on-done" }
    });
    format!("{}\n", mascc_stig_core::json::pretty(&doc))
}

/// Write .mascc/policy.json with the defaults into the main workspace (else this one) when the repository has no policy:
/// none there, none committed at HEAD, and no local policy. Returns what happened, in words, and whether the file there
/// is setup's own (written now, or by an earlier setup and unchanged since), for the local exclude.
fn write_default_policy(ctx: &RepoContext, dry_run: bool) -> Option<(String, bool)> {
    use mascc_stig_core::policy::{local_policy_path, repo_policy_path};
    let root = main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let file = repo_policy_path(&root);
    let rel = POLICY_FILE;
    if file.exists() || repo_policy_path(&ctx.repo.workspace_root).exists() {
        let ours = std::fs::read_to_string(&file).is_ok_and(|t| t == default_policy_text());
        return Some((format!("{rel} is already there"), ours));
    }
    let local = local_policy_path(&ctx.repo.common_dir);
    if local.exists() {
        return Some((format!("using the local policy ({})", local.display()), false));
    }
    if mascc_stig_git::git::git_maybe(&root, &["cat-file", "-e", &format!("HEAD:{rel}")]).is_some() {
        return Some((format!("{rel} is committed"), false));
    }
    if dry_run {
        return Some((format!("would write {rel} with the default settings"), false));
    }
    let r = (|| -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(file.parent().unwrap())?;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&file)?;
        f.write_all(default_policy_text().as_bytes())
    })();
    match r {
        Ok(()) => Some((format!("wrote {rel} with the default settings (landing reads the committed target policy; to enable these checks, commit it: `git add -f {rel}`)"), true)),
        Err(e) => Some((format!("could not write {rel}: {e}"), false)),
    }
}

/// The line on the local exclude: which of mascc's files setup added to it, and which it left out and why. None when
/// every file was already there.
fn exclude_line(results: &[ExcludeResult], file: &Path) -> Option<String> {
    let of = |state: ExcludeState| {
        let mut rels: Vec<&str> = results.iter().filter(|r| r.state == state).map(|r| r.rel).collect();
        rels.dedup();
        rels.join(", ")
    };
    let (added, ignored, tracked) = (of(ExcludeState::Added), of(ExcludeState::Ignored), of(ExcludeState::Tracked));
    if added.is_empty() && ignored.is_empty() && tracked.is_empty() {
        return None;
    }
    let mut parts = vec![];
    if !added.is_empty() {
        parts.push(format!("added {added}, so that git status doesn't show them and agents don't commit them (`mascc uninstall` removes these lines)"));
    }
    if !ignored.is_empty() {
        parts.push(format!("not needed for {ignored} (the repository ignores them already)"));
    }
    if !tracked.is_empty() {
        parts.push(format!("left out {tracked} (git tracks them)"));
    }
    Some(format!("Local exclude ({}): {}.", file.display(), parts.join("; ")))
}

fn git_hook_verb(r: &HookFileResult, dry_run: bool) -> &'static str {
    match r.change {
        HookChange::Unchanged => "already up to date",
        HookChange::Updated => {
            if dry_run {
                "would update"
            } else {
                "updated"
            }
        }
        _ => {
            if dry_run {
                "would install"
            } else {
                "installed"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options() {
        let (ag, rest) = parse_agent_arg(&a(&["--agent", "all", "--dry-run"])).unwrap();
        assert_eq!(ag.unwrap(), vec!["claude-code", "codex"]);
        assert_eq!(rest, a(&["--dry-run"]));
        assert_eq!(parse_agent_arg(&a(&["--agent=nope"])).unwrap_err(), "--agent must be one of claude-code, codex, all");
        let o = parse_scope_args(&a(&["--scope=user", "--dry-run", "--print"]), &["--print"]).unwrap();
        assert_eq!((o.scope, o.dry_run, o.flags.contains("--print")), ("user", true, true));
        assert_eq!(parse_scope_args(&a(&["--scope", "nope"]), &[]).err().unwrap(), "--scope must be one of local, project, user");
        assert_eq!(parse_scope_args(&a(&["--x"]), &[]).err().unwrap(), "unknown option '--x'");
    }

    #[test]
    fn default_policy_is_valid() {
        let v: serde_json::Value = serde_json::from_str(&default_policy_text()).unwrap();
        assert!(mascc_stig_core::policy::validate_policy(&v, "policy.json").is_ok());
    }
}
