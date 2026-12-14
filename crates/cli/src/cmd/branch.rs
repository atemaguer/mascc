//! mascc branch (spec/cli.md "mascc branch"): the outer level, branches of one shared repository
//! coordinating through the shared remote only (mascc-stig-check `branches`).
//!
//! - `publish`: mark this branch as a source (it intends to land into the target), build its summary and push it as
//!   `refs/mascc/obs/<branch>` (the pre-push git hook publishes each source pushed).
//! - `private`: mark it as not a source, and delete its summary from the remote.
//! - `fetch`: fetch the other branches and their summaries; tell this machine's inner agents what concerns them.
//! - `check`: the outer landing check of a branch against the target (works on a git host: no store needed).
//! - `show`: this branch's summary, as `publish` would push it.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::out;
use crate::args::{flag, parse_cli, string, Cli, Parsed};
use crate::context::{cwd, log_error, resolve_context};
use mascc_stig_check::branch_intent::{self, Intent};
use mascc_stig_check::branches::{self, CheckReport, FetchReport};
use mascc_stig_core::policy::{default_policy, load_policy, Policy};
use mascc_stig_store::Store;
use mascc_stig_git::git::{git_maybe, rev_parse};
use serde_json::{json, Value};

const USAGE: &str = include_str!("../../help/branch.txt");

/// Where the command runs git, its policy and its store (None: not enabled, or a bare repository on a git host).
struct Here {
    dir: PathBuf,
    policy: Policy,
    ctx: Option<mascc_stig_git::RepoContext>,
}

fn here() -> Option<Here> {
    let c = cwd();
    if let Some(ctx) = resolve_context(&c) {
        let policy = load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| default_policy());
        let dir = mascc_stig_git::find_repo(&c).map(|r| r.workspace_root).unwrap_or_else(|| ctx.repo.workspace_root.clone());
        return Some(Here { dir, policy, ctx: Some(ctx) });
    }
    // A bare repository (a git host's pre-receive hook): git works in it, there is no workspace and no store.
    git_maybe(&c, &["rev-parse", "--git-dir"])?;
    Some(Here { dir: c, policy: default_policy(), ctx: None })
}

fn remote_of(p: &Parsed, h: &Here) -> String {
    p.str("remote").map(str::to_string).unwrap_or_else(|| h.policy.branches.remote.clone())
}

fn has_remote(dir: &Path, remote: &str) -> bool {
    git_maybe(dir, &["remote", "get-url", remote]).is_some_and(|u| !u.is_empty())
}

fn current_branch(dir: &Path) -> Option<String> {
    git_maybe(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).filter(|b| !b.is_empty())
}

fn open_store(h: &Here) -> Option<mascc_stig_store::SqliteStore> {
    let ctx = h.ctx.as_ref().filter(|c| c.is_enabled())?;
    crate::context::open_store(&ctx.db_path).ok()
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [string("remote"), string("target"), string("branch"), flag("json"), flag("offline"), flag("hook")];
    let p = match parse_cli("branch", args, &opts, USAGE, true) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    let sub = p.positionals.first().map(String::as_str).unwrap_or("");
    let Some(h) = here() else {
        eprintln!("mascc branch: not inside a git repository");
        return Ok(2);
    };
    match sub {
        "publish" if p.flag("hook") => Ok(publish_from_hook(&p, &h)),
        "publish" => publish_cmd(&p, &h),
        "private" => private_cmd(&p, &h),
        "fetch" => fetch_cmd(&p, &h),
        "check" => check_cmd(&p, &h),
        "show" => show_cmd(&p, &h),
        "" => {
            eprint!("mascc branch: expected a subcommand (publish, private, fetch, check, show)\n\n{USAGE}");
            Ok(2)
        }
        other => {
            eprint!("mascc branch: unknown subcommand '{other}'\n\n{USAGE}");
            Ok(2)
        }
    }
}

// ---------------------------------------------------------------- publish

struct Published {
    branch: String,
    tip: String,
    commit: String,
    changed: bool,
    pushed: bool,
    reason: Option<String>,
}

/// Build `branch`'s summary at `tip` (None: its local branch) and push it. `fetch_first`: fetch the target and the
/// remote's summaries before (not when the caller just did).
fn publish_one(h: &Here, branch: &str, remote: &str, tip: Option<&str>, fetch_first: bool) -> Result<Published, String> {
    let dir = &h.dir;
    let remote_ok = has_remote(dir, remote);
    if remote_ok && fetch_first {
        // The target as the remote has it, and the summary the remote has (the new one's parent).
        if let Err(e) = branches::fetch(dir, remote) {
            log_error(h.ctx.as_ref().map(|c| c.data_dir.as_path()), &format!("mascc branch publish: {e}"));
        }
    }
    let target = branches::outer_target(dir, h.policy.branches.target.as_deref(), remote).ok_or("no target branch found (set branches.target or pass --target)")?;
    if target == branch {
        return Err(format!("{branch} is the target branches land into: it has no summary"));
    }
    let tip = match tip {
        Some(t) => t.to_string(),
        None => rev_parse(dir, &format!("refs/heads/{branch}")).ok_or_else(|| format!("no branch {branch}"))?,
    };
    let (_, target_tip) = branches::resolve_target(dir, &target, remote).ok_or_else(|| format!("no branch {target}"))?;
    let db = open_store(h);
    let summary = branches::build_summary(db.as_ref(), dir, branch, &tip, &target, &target_tip).map_err(|e| e.to_string())?;
    let fetched = format!("{}{branch}", branches::fetched_prefix(remote));
    let parent = rev_parse(dir, &fetched).or_else(|| rev_parse(dir, &branches::obs_ref(branch)));
    let (commit, changed) = branches::record_summary(dir, branch, &summary, parent.as_deref())?;
    if let Some(ctx) = &h.ctx {
        if ctx.is_enabled() {
            let _ = std::fs::create_dir_all(branches::state_dir(&ctx.data_dir));
        }
    }
    if !remote_ok {
        return Ok(Published { branch: branch.into(), tip, commit, changed, pushed: false, reason: Some(format!("no remote {remote}")) });
    }
    let r = branches::obs_ref(branch);
    // --no-verify: not the pre-push hook again (it runs this).
    match mascc_stig_git::git::git(dir, &["push", "--quiet", "--no-verify", remote, &format!("{r}:{r}")]) {
        Ok(_) => {
            let _ = mascc_stig_git::git::git(dir, &["update-ref", &fetched, &commit]);
            Ok(Published { branch: branch.into(), tip, commit, changed, pushed: true, reason: None })
        }
        Err(e) => Err(format!("could not push {r} to {remote}: {e}")),
    }
}

fn published_json(x: &Published, remote: &str) -> Value {
    json!({ "branch": x.branch, "tip": x.tip, "commit": x.commit, "changed": x.changed, "published": x.pushed, "remote": remote, "reason": x.reason })
}

/// The target as configured or found (for the intent's words and the pull request's base).
fn target_here(h: &Here, p: &Parsed, remote: &str) -> Option<String> {
    branches::outer_target(&h.dir, p.str("target").or(h.policy.branches.target.as_deref()), remote)
}

/// A branch's intent here, asking the policy's pull request source.
fn intent_of(h: &Here, branch: &str, target: &str) -> Intent {
    let prs = branch_intent::pull_requests_of(&h.policy.branches);
    branch_intent::decide(&h.dir, &h.policy.branches, prs.as_ref(), branch, target)
}

fn publish_cmd(p: &Parsed, h: &Here) -> crate::Result<i32> {
    let remote = remote_of(p, h);
    let Some(branch) = p.str("branch").map(str::to_string).or_else(|| current_branch(&h.dir)) else {
        eprintln!("mascc branch publish: not on a branch (pass --branch <branch>)");
        return Ok(2);
    };
    if target_here(h, p, &remote).as_deref() == Some(branch.as_str()) {
        eprintln!("mascc branch publish: {branch} is the target branches land into: it has no summary");
        return Ok(1);
    }
    // The owner's word: this branch is a source from now on (until `mascc branch private`).
    if let Err(e) = branch_intent::set_mark(&h.dir, &branch, true) {
        eprintln!("mascc branch publish: could not mark {branch} as a source: {e}");
        return Ok(1);
    }
    match publish_one(h, &branch, &remote, None, true) {
        Ok(x) => {
            if p.flag("json") {
                let mut j = published_json(&x, &remote);
                j["intent"] = json!("source");
                out(&format!("{}\n", mascc_stig_core::json::pretty(&j)));
            } else if x.pushed {
                out(&format!("{} is a source: published its summary at {} to {remote} ({})\n", x.branch, short(&x.tip), branches::obs_ref(&x.branch)));
            } else {
                out(&format!("{} is a source: recorded its summary at {} in {} ({})\n", x.branch, short(&x.tip), branches::obs_ref(&x.branch), x.reason.as_deref().unwrap_or("")));
            }
            Ok(0)
        }
        Err(e) => {
            eprintln!("mascc branch publish: {e}");
            Ok(1)
        }
    }
}

/// From the pre-push git hook: `mascc branch publish --hook --remote <remote>`, with git's lines on stdin
/// (`<local ref> <local sha> <remote ref> <remote sha>`). Publishes the summary of each branch pushed that is a
/// source (branch_intent); a listen-only or private branch publishes nothing. Never fails the push: problems go to
/// the state directory's error log.
fn publish_from_hook(p: &Parsed, h: &Here) -> i32 {
    let remote = remote_of(p, h);
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let target = branches::outer_target(&h.dir, h.policy.branches.target.as_deref(), &remote);
    for line in input.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(sha)) = (f.first(), f.get(1)) else { continue };
        let Some(branch) = local.strip_prefix("refs/heads/") else { continue };
        if sha.bytes().all(|b| b == b'0') || Some(branch) == target.as_deref() {
            continue; // a deletion, or the target itself
        }
        if !target.as_deref().is_some_and(|t| intent_of(h, branch, t).source) {
            continue;
        }
        if let Err(e) = publish_one(h, branch, &remote, None, true) {
            log_error(h.ctx.as_ref().map(|c| c.data_dir.as_path()), &format!("mascc branch publish (pre-push): {e}"));
        }
    }
    0
}

/// Delete `branch`'s summary here and on the remote. Returns whether the remote had one.
fn unpublish(dir: &Path, branch: &str, remote: &str) -> Result<bool, String> {
    let r = branches::obs_ref(branch);
    let fetched = format!("{}{branch}", branches::fetched_prefix(remote));
    for local in [&r, &fetched] {
        if rev_parse(dir, local).is_some() {
            mascc_stig_git::git::git(dir, &["update-ref", "-d", local]).map_err(|e| e.to_string())?;
        }
    }
    if !has_remote(dir, remote) {
        return Ok(false);
    }
    let on_remote = mascc_stig_git::git::git(dir, &["ls-remote", remote, &r]).map_err(|e| format!("could not reach {remote}: {e}"))?;
    if on_remote.trim().is_empty() {
        return Ok(false);
    }
    mascc_stig_git::git::git(dir, &["push", "--quiet", "--no-verify", remote, &format!(":{r}")]).map_err(|e| format!("could not delete {r} on {remote}: {e}"))?;
    Ok(true)
}

/// `mascc branch private`: the owner's word that the branch is not a source; its summary is deleted from the remote.
/// An open pull request is stronger than the mark: then the branch stays a source and nothing is deleted.
fn private_cmd(p: &Parsed, h: &Here) -> crate::Result<i32> {
    let remote = remote_of(p, h);
    let Some(branch) = p.str("branch").map(str::to_string).or_else(|| current_branch(&h.dir)) else {
        eprintln!("mascc branch private: not on a branch (pass --branch <branch>)");
        return Ok(2);
    };
    if let Err(e) = branch_intent::set_mark(&h.dir, &branch, false) {
        eprintln!("mascc branch private: could not mark {branch}: {e}");
        return Ok(1);
    }
    if let Some(ctx) = h.ctx.as_ref().filter(|c| c.is_enabled()) {
        let _ = std::fs::create_dir_all(branches::state_dir(&ctx.data_dir)); // it listens: the background fetch is on
    }
    let target = target_here(h, p, &remote).unwrap_or_else(|| "main".into());
    let intent = intent_of(h, &branch, &target);
    let (deleted, error) = if intent.source {
        (false, None)
    } else {
        match unpublish(&h.dir, &branch, &remote) {
            Ok(d) => (d, None),
            Err(e) => (false, Some(e)),
        }
    };
    if p.flag("json") {
        let mut j = intent.to_json(&target);
        j["deleted"] = json!(deleted);
        j["remote"] = json!(remote);
        j["error"] = json!(error);
        out(&format!("{}\n", mascc_stig_core::json::pretty(&j)));
    } else if intent.source {
        out(&format!("marked {branch} private, but it is still a {}: the mark counts once that is no longer so\n", intent.words(&target)));
    } else if deleted {
        out(&format!("{branch} is private: deleted its summary from {remote} ({}); it still gets news of the other branches\n", branches::obs_ref(&branch)));
    } else {
        out(&format!("{branch} is private: {remote} had no summary of it; it still gets news of the other branches\n"));
    }
    if let Some(e) = &error {
        eprintln!("mascc branch private: {e}");
        return Ok(1);
    }
    Ok(0)
}

fn short(c: &str) -> String {
    c.chars().take(10).collect()
}

// ---------------------------------------------------------------- fetch

/// Fetch and analyse once; the news goes to the inner agents and to `branches/news.json`.
pub fn fetch_once(ctx: &mascc_stig_git::RepoContext, policy: &Policy, remote: &str, now: i64) -> Result<FetchReport, String> {
    let dir = mascc_stig_hooks::workspace::main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    if !has_remote(&dir, remote) {
        return Err(format!("no remote {remote} (pass --remote, or set branches.remote)"));
    }
    let _ = std::fs::create_dir_all(branches::state_dir(&ctx.data_dir));
    // The shared target's tip before the fetch: a move the fetch brings is a `target-moved` event.
    let before = branches::outer_target(&dir, policy.branches.target.as_deref(), remote).and_then(|t| branches::resolve_target(&dir, &t, remote)).map(|(_, c)| c);
    let fetched = branches::fetch(&dir, remote);
    let target = branches::outer_target(&dir, policy.branches.target.as_deref(), remote).ok_or("no target branch found (set branches.target)")?;
    let db = crate::context::open_store(&ctx.db_path).map_err(|e| e.to_string())?;
    // This machine's own branches: a source's summary follows what the remote has of the branch; an explicitly
    // private one's is deleted.
    let open = db.list_txns(Some("open"), None).map_err(|e| e.to_string())?;
    let own = branches::here_branches(&db, &dir, &open).map_err(|e| e.to_string())?;
    let h = Here { dir: dir.clone(), policy: policy.clone(), ctx: Some(ctx.clone()) };
    let mut intents = vec![];
    for b in own.iter().filter(|b| **b != target) {
        let intent = intent_of(&h, b, &target);
        if let Err(e) = follow_intent(&h, &intent, remote) {
            log_error(Some(&ctx.data_dir), &format!("mascc branch fetch: {b}: {e}"));
        }
        intents.push(intent.to_json(&target));
    }
    let mut rep = branches::analyse(&db, &dir, remote, &target, now, policy.branches.dormant_after_ms).map_err(|e| e.to_string())?;
    // Work state at the outer level: the target's move (a `target-moved` event), then this machine's
    // branches and every branch a summary describes, against the target as fetched; a change is a `state` event.
    if let Err(e) = mascc_stig_check::state::record_outer_move(&db, &dir.to_string_lossy(), &target, remote, before.as_deref()) {
        log_error(Some(&ctx.data_dir), &format!("mascc branch fetch: the move of {target}: {e}"));
    }
    let mut known: Vec<String> = own.iter().filter(|b| **b != target).cloned().collect();
    for (b, _) in branches::known_summaries(&dir) {
        if b != target && !known.contains(&b) {
            known.push(b);
        }
    }
    if let Err(e) = mascc_stig_check::state::record_branches(&db, &dir.to_string_lossy(), &target, remote, &known) {
        log_error(Some(&ctx.data_dir), &format!("mascc branch fetch: the branches' state: {e}"));
    }
    if let Err(e) = fetched {
        rep.error = Some(e);
    }
    let mut saved = rep.to_json();
    saved["intents"] = json!(intents);
    saved["fetchedAt"] = json!(now);
    let file = branches::news_file(&ctx.data_dir);
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, mascc_stig_core::json::pretty(&saved) + "\n").and_then(|_| std::fs::rename(&tmp, &file)).map_err(|e| e.to_string())?;
    Ok(rep)
}

/// After a fetch: publish a source's summary when the remote has the branch at a tip its summary does not describe
/// yet (also the first time: a branch that just became a source gets its summary at once, from its history); delete
/// an explicitly private branch's summary. A branch that is listen-only by default is left alone (its summary, if
/// any, may be its owner's, published from another machine).
fn follow_intent(h: &Here, intent: &Intent, remote: &str) -> Result<(), String> {
    let b = &intent.branch;
    let fetched = format!("{}{b}", branches::fetched_prefix(remote));
    if intent.private() {
        if rev_parse(&h.dir, &fetched).is_some() {
            unpublish(&h.dir, b, remote)?;
        }
        return Ok(());
    }
    if !intent.source {
        return Ok(());
    }
    let Some(remote_tip) = rev_parse(&h.dir, &format!("refs/remotes/{remote}/{b}")) else { return Ok(()) };
    let summary_tip = branches::read_summary(&h.dir, &fetched).and_then(|s| s["tip"].as_str().map(str::to_string));
    if summary_tip.as_deref() == Some(remote_tip.as_str()) {
        return Ok(());
    }
    publish_one(h, b, remote, Some(&remote_tip), false).map(|_| ())
}

fn fetch_cmd(p: &Parsed, h: &Here) -> crate::Result<i32> {
    let Some(ctx) = h.ctx.as_ref().filter(|c| c.is_enabled()) else {
        eprintln!("mascc: not enabled for this repo (run `mascc setup`)");
        return Ok(2);
    };
    let remote = remote_of(p, h);
    let now = mascc_stig_core::clock::now_ms();
    match fetch_once(ctx, &h.policy, &remote, now) {
        Ok(rep) => {
            if p.flag("json") {
                out(&format!("{}\n", mascc_stig_core::json::pretty(&rep.to_json())));
            } else {
                out(&fetch_text(&rep));
            }
            Ok(if rep.error.is_some() { 1 } else { 0 })
        }
        Err(e) => {
            eprintln!("mascc branch fetch: {e}");
            Ok(1)
        }
    }
}

fn fetch_text(rep: &FetchReport) -> String {
    let mut s = format!("fetched {} other branch{} from {} (target {})\n", rep.branches.len(), if rep.branches.len() == 1 { "" } else { "es" }, rep.remote, rep.target);
    for n in &rep.news {
        s.push_str(&format!("  {}: {} {} — for {}\n", n["branch"].as_str().unwrap_or(""), n["path"].as_str().unwrap_or(""), n["what"].as_str().unwrap_or(""), n["for"].as_str().unwrap_or("")));
    }
    if rep.queued > 0 {
        s.push_str(&format!("queued {} warning{} to this machine's agents\n", rep.queued, if rep.queued == 1 { "" } else { "s" }));
    }
    if let Some(e) = &rep.error {
        s.push_str(&format!("error: {e}\n"));
    }
    s
}

/// The background runner's step (`mascc daemon --branches`): fetch and analyse once, when due. Never in a hook.
pub fn background() -> i32 {
    let Some(ctx) = resolve_context(&cwd()).filter(|c| c.is_enabled()) else { return 1 };
    let policy = load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| default_policy());
    if policy.branches.fetch_interval_ms <= 0 {
        return 0;
    }
    let lock = branches::state_dir(&ctx.data_dir).join("fetch.lock");
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
        Ok(_) => {}
        Err(_) => {
            // Another runner fetches; a lock older than ten minutes is stale.
            let old = std::fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e.as_secs() > 600);
            if !old {
                return 0;
            }
        }
    }
    let r = fetch_once(&ctx, &policy, &policy.branches.remote, mascc_stig_core::clock::now_ms());
    let _ = std::fs::remove_file(&lock);
    match r {
        Ok(_) => 0,
        Err(e) => {
            log_error(Some(&ctx.data_dir), &format!("mascc daemon --branches: {e}"));
            1
        }
    }
}

// ---------------------------------------------------------------- check

fn check_cmd(p: &Parsed, h: &Here) -> crate::Result<i32> {
    let remote = remote_of(p, h);
    let dir = &h.dir;
    let Some(branch) = p.positionals.get(1).cloned().or_else(|| p.str("branch").map(str::to_string)).or_else(|| current_branch(dir)) else {
        eprintln!("mascc branch check: not on a branch (name the branch: `mascc branch check <branch>`)");
        return Ok(2);
    };
    if !p.flag("offline") && has_remote(dir, &remote) {
        let _ = branches::fetch(dir, &remote);
    }
    let configured = p.str("target").or(h.policy.branches.target.as_deref());
    let Some(target) = branches::outer_target(dir, configured, &remote) else {
        eprintln!("mascc branch check: no target branch found (pass --target <branch>)");
        return Ok(2);
    };
    let Some(tip) = branches::resolve_branch(dir, &branch, &remote) else {
        eprintln!("mascc branch check: no branch or commit {branch}");
        return Ok(2);
    };
    let Some((_, target_tip)) = branches::resolve_target(dir, &target, &remote) else {
        eprintln!("mascc branch check: no branch {target}");
        return Ok(2);
    };
    let summaries = branches::known_summaries(dir);
    let mut own = summaries.iter().find(|(b, _)| *b == branch).map(|(_, s)| s.clone());
    if own.as_ref().is_none_or(|s| s["tip"].as_str() != Some(tip.as_str())) {
        if let Some(db) = open_store(h) {
            own = branches::build_summary(Some(&db), dir, &branch, &tip, &target, &target_tip).ok().or(own);
        }
    }
    let rep = match branches::check_branch(dir, &branch, &tip, &target, &target_tip, &summaries, own.as_ref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("mascc branch check: {e}");
            return Ok(2);
        }
    };
    if p.flag("json") {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&rep.to_json())));
    } else {
        out(&check_text(&rep));
    }
    Ok(if rep.passed() { 0 } else { 1 })
}

fn check_text(rep: &CheckReport) -> String {
    let mut s = format!("branch {} ({}) against {} ({}), merge base {}\n", rep.branch, short(&rep.tip), rep.target, short(&rep.target_tip), short(&rep.merge_base));
    if !rep.landed.is_empty() {
        let names: Vec<&str> = rep.landed.iter().filter_map(|l| l["branch"].as_str()).collect();
        s.push_str(&format!("landed on {} since: {}\n", rep.target, names.join(", ")));
    }
    for f in &rep.findings {
        let at = match f["line"].as_i64() {
            Some(l) => format!("{}:{l}", f["path"].as_str().unwrap_or("")),
            None => f["path"].as_str().unwrap_or("").to_string(),
        };
        s.push_str(&format!("  {at}  {}  {}  [{}]{}\n", f["severity"].as_str().unwrap_or(""), f["message"].as_str().unwrap_or(""), f["kind"].as_str().unwrap_or(""), if f["level"] == json!("warn") { " (warn)" } else { "" }));
    }
    let blocking = rep.findings.iter().filter(|f| f["level"] == json!("error")).count();
    if blocking == 0 {
        s.push_str(&format!("✓ no blocking findings: {} can land on {}\n", rep.branch, rep.target));
    } else {
        s.push_str(&format!("✗ {blocking} blocking finding{}: merge {} into {} and fix them\n", if blocking == 1 { "" } else { "s" }, rep.target, rep.branch));
    }
    s
}

// ---------------------------------------------------------------- show

fn show_cmd(p: &Parsed, h: &Here) -> crate::Result<i32> {
    let remote = remote_of(p, h);
    let dir = &h.dir;
    let Some(branch) = p.positionals.get(1).cloned().or_else(|| p.str("branch").map(str::to_string)).or_else(|| current_branch(dir)) else {
        eprintln!("mascc branch show: not on a branch (name the branch)");
        return Ok(2);
    };
    let configured = p.str("target").or(h.policy.branches.target.as_deref());
    let Some(target) = branches::outer_target(dir, configured, &remote) else {
        eprintln!("mascc branch show: no target branch found (pass --target <branch>)");
        return Ok(2);
    };
    let (Some(tip), Some((_, target_tip))) = (branches::resolve_branch(dir, &branch, &remote), branches::resolve_target(dir, &target, &remote)) else {
        eprintln!("mascc branch show: no branch {branch} or {target}");
        return Ok(2);
    };
    let db = open_store(h);
    let s = match branches::build_summary(db.as_ref(), dir, &branch, &tip, &target, &target_tip) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mascc branch show: {e}");
            return Ok(2);
        }
    };
    if p.flag("json") {
        out(&branches::summary_text(&s));
    } else {
        out(&format!(
            "{} at {} since {} ({}): {} commit(s), reads known: {}\n",
            branch,
            short(&tip),
            short(s["mergeBase"].as_str().unwrap_or("")),
            target,
            s["commits"].as_array().map(Vec::len).unwrap_or(0),
            s["readsKnown"].as_str().unwrap_or("")
        ));
        for w in s["writes"].as_array().into_iter().flatten() {
            let syms: Vec<String> = w["symbols"].as_array().into_iter().flatten().map(|x| format!("{} ({})", x["qualname"].as_str().unwrap_or(""), x["change"].as_str().unwrap_or(""))).collect();
            out(&format!("  wrote {} [{}]{}\n", w["path"].as_str().unwrap_or(""), w["source"].as_str().unwrap_or(""), if syms.is_empty() { String::new() } else { format!(": {}", syms.join(", ")) }));
        }
        for r in s["reads"].as_array().into_iter().flatten() {
            out(&format!("  read  {}{}\n", r["path"].as_str().unwrap_or(""), r["lines"].as_array().map(|l| format!(" lines {}–{}", l[0], l[1])).unwrap_or_default()));
        }
    }
    Ok(0)
}

/// The "other branches" section of `mascc status`: from the last fetch (None: no fetch yet).
pub fn status_section(data_dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(branches::news_file(data_dir)).ok()?;
    serde_json::from_str(&text).ok()
}
