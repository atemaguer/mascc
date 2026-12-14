//! Which kind of workspace a sandbox's agents work in: `MASCC_TEST_WORKSPACE_KIND` (this harness's own setting; mascc
//! never reads it).
//!
//! - `worktree` (or unset): every workspace is a git worktree of the sandbox's repository (`git worktree add`).
//! - `clone`: every workspace is a clone of the repository's shared remote, made with `mascc workspace new --kind
//!   clone` (the remote: a bare repository in the sandbox's state directory). A sandbox with no `setup` keeps git
//!   worktrees (mascc can make a clone only where it is enabled).
//! - `mixed`: the kinds alternate in the order the workspaces are made: a clone first, then a worktree, and so on.
//!
//! With clones, the sandbox's mascc processes publish at every write (`MASCC_TEST_PUBLISH_INTERVAL_MS=0`), so a test
//! sees a peer's write at its next step as it does with worktrees. Tests that are about git worktrees themselves skip
//! themselves with [`skip_with_clones`].
//!
//! In a clone, [`crate::git`] fetches the target first when the command names it (`git merge main`, `git rebase
//! main`): a person working in a clone fetches before merging the target (the clone's own `main` follows the remote's,
//! see [`refresh_target`]).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The workspace kinds a run of the suite uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Worktree,
    Clone,
    Mixed,
}

/// The mode of this run (`MASCC_TEST_WORKSPACE_KIND`).
pub fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| match std::env::var("MASCC_TEST_WORKSPACE_KIND").as_deref().map(str::trim) {
        Ok("clone") | Ok("clones") => Mode::Clone,
        Ok("mixed") => Mode::Mixed,
        Ok("") | Ok("worktree") | Ok("worktrees") | Ok("git-worktree") | Err(_) => Mode::Worktree,
        Ok(other) => panic!("MASCC_TEST_WORKSPACE_KIND={other}: expected worktree, clone or mixed"),
    })
}

/// Whether this run makes any clones.
pub fn with_clones() -> bool {
    mode() != Mode::Worktree
}

/// Whether the `n`-th workspace a sandbox makes (from 0) is a clone.
pub fn nth_is_clone(n: usize) -> bool {
    match mode() {
        Mode::Worktree => false,
        Mode::Clone => true,
        Mode::Mixed => n.is_multiple_of(2),
    }
}

/// Skip a test that is about git worktrees themselves when this run makes clones: prints why, returns true.
pub fn skip_with_clones(reason: &str) -> bool {
    if with_clones() {
        eprintln!("skipped with MASCC_TEST_WORKSPACE_KIND={:?}: {reason}", mode());
        return true;
    }
    false
}

/// Skip a test whose workspace `name` is a clone in this run, when the test is about what only a git worktree does:
/// prints why, returns true.
pub fn skip_if_clone(sb: &crate::Sandbox, name: &str, reason: &str) -> bool {
    if sb.is_clone(name) {
        eprintln!("skipped: workspace {name} is a clone in this run (MASCC_TEST_WORKSPACE_KIND={:?}): {reason}", mode());
        return true;
    }
    false
}

/// What a clone's `.git/config` says (its `[mascc]` section and its origin), if `dir` is in a clone mascc made.
#[derive(Debug, Clone)]
pub struct CloneInfo {
    pub root: PathBuf,
    pub coordinator: PathBuf,
    pub target: String,
    pub id: String,
}

/// The clone `dir` is in (None: not a clone mascc made).
pub fn clone_at(dir: &Path) -> Option<CloneInfo> {
    let mut d = dir.to_path_buf();
    loop {
        let git = d.join(".git");
        if git.is_dir() {
            let text = fs::read_to_string(git.join("config")).ok()?;
            let get = |k: &str| section_value(&text, "mascc", k);
            return Some(CloneInfo { root: d.clone(), coordinator: PathBuf::from(get("coordinator")?), target: get("target").unwrap_or_else(|| "main".into()), id: get("workspace")? });
        }
        if git.exists() {
            return None;
        }
        if !d.pop() {
            return None;
        }
    }
}

fn section_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    let mut found = None;
    for l in text.lines().map(str::trim) {
        if l.starts_with('[') {
            inside = l.trim_matches(|c| c == '[' || c == ']').eq_ignore_ascii_case(section);
        } else if inside {
            if let Some((k, v)) = l.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    found = Some(v.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    found
}

/// In a clone, before a git command that names its target: the coordinator's target pushed to the remote (as a person
/// pushes a commit made there), then fetched, and the clone's own branch of that name moved to it.
pub fn refresh_target(c: &CloneInfo, env: &std::collections::BTreeMap<String, String>) {
    let run = |cwd: &Path, args: &[&str]| crate::process::spawn(&crate::argv!["git", args], cwd, None, Some(env));
    let remote = run(&c.root, &["config", "--get", "remote.origin.url"]).stdout.trim().to_string();
    if remote.is_empty() {
        return;
    }
    let t = c.target.as_str();
    run(&c.coordinator, &["push", "-q", "--no-verify", &remote, &format!("refs/heads/{t}:refs/heads/{t}")]);
    run(&c.root, &["fetch", "-q", "--no-tags", "origin", &format!("+refs/heads/{t}:refs/remotes/origin/{t}")]);
    let head = run(&c.root, &["symbolic-ref", "-q", "--short", "HEAD"]).stdout.trim().to_string();
    if head != t {
        run(&c.root, &["update-ref", &format!("refs/heads/{t}"), &format!("refs/remotes/origin/{t}")]);
    }
}

/// Before `git <args>` in `cwd`: in a clone, when the command names the clone's target, [`refresh_target`].
pub fn before_git<A: AsRef<str>>(cwd: &Path, args: &[A]) {
    let Some(c) = clone_at(cwd) else {
        publish_named_clones(cwd, args);
        return;
    };
    let t = c.target.as_str();
    let names = |a: &str| a == t || a.starts_with(&format!("{t}~")) || a.starts_with(&format!("{t}^")) || a.contains(&format!("..{t}")) || a.starts_with(&format!("{t}.."));
    if args.iter().any(|a| names(a.as_ref())) {
        let env: std::collections::BTreeMap<String, String> =
            crate::process::current_env().into_iter().chain(crate::GIT_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string()))).chain([("HOME".to_string(), std::env::temp_dir().to_string_lossy().into_owned())]).collect();
        refresh_target(&c, &env);
    }
}

/// Before `git <args>` in the main checkout: a clone next to it (`wt-*`) whose branch the command names publishes
/// first, so the main checkout's repository has its branch as it is (a person merging a clone's branch fetches it).
fn publish_named_clones<A: AsRef<str>>(cwd: &Path, args: &[A]) {
    let Some(parent) = cwd.parent() else { return };
    let Ok(dirs) = fs::read_dir(parent) else { return };
    for d in dirs.filter_map(|e| e.ok()).map(|e| e.path()) {
        if !d.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("wt-")) {
            continue;
        }
        let Some(c) = clone_at(&d) else { continue };
        if c.coordinator != cwd {
            continue;
        }
        let Ok(head) = fs::read_to_string(d.join(".git/HEAD")) else { continue };
        let Some(branch) = head.trim().strip_prefix("ref: refs/heads/") else { continue };
        let names = |a: &str| a == branch || a.starts_with(&format!("{branch}~")) || a.starts_with(&format!("{branch}^")) || a.contains(&format!("..{branch}")) || a.starts_with(&format!("{branch}.."));
        if args.iter().any(|a| names(a.as_ref())) {
            publish_clone(&d);
        }
    }
}

/// The mascc command line and environment of each sandbox, by its directory: so that [`after_git`] can run mascc in a
/// sandbox's clone (registered by `Sandbox::with`).
type Registered = Vec<(PathBuf, Vec<String>, std::collections::BTreeMap<String, String>)>;

fn sandboxes() -> &'static std::sync::Mutex<Registered> {
    static S: OnceLock<std::sync::Mutex<Registered>> = OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

pub(crate) fn register_sandbox(base: &Path, bin: Vec<String>, env: std::collections::BTreeMap<String, String>) {
    let mut s = sandboxes().lock().unwrap_or_else(|e| e.into_inner());
    s.retain(|(b, _, _)| b != base);
    s.push((base.to_path_buf(), bin, env));
}

pub(crate) fn forget_sandbox(base: &Path) {
    sandboxes().lock().unwrap_or_else(|e| e.into_inner()).retain(|(b, _, _)| b != base);
}

/// The git commands that change what a workspace holds (its HEAD, its branch, its files or index).
const CHANGING: &[&str] = &["commit", "merge", "rebase", "reset", "checkout", "switch", "cherry-pick", "revert", "stash", "am", "pull", "restore", "rm", "mv", "add", "apply"];

/// After `git <args>` in a clone, when the command changes what it holds: `mascc workspace publish` there, as the
/// PostToolUse hook of the agent's own git call would.
pub fn after_git<A: AsRef<str>>(cwd: &Path, args: &[A]) {
    let Some(first) = args.iter().map(|a| a.as_ref()).find(|a| !a.starts_with('-')) else { return };
    if !CHANGING.contains(&first) {
        return;
    }
    publish_clone(cwd);
}

/// `mascc workspace publish` in the clone `dir` is in (with its sandbox's environment): the clone pushes its state, and
/// the main checkout's repository takes it in (its branch among it).
fn publish_clone(dir: &Path) {
    let Some(c) = clone_at(dir) else { return };
    let found = sandboxes().lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(b, _, _)| c.root.starts_with(b)).cloned();
    let Some((_, bin, env)) = found else { return };
    let argv: Vec<String> = bin.iter().cloned().chain(["workspace".to_string(), "publish".to_string()]).collect();
    crate::process::spawn(&argv, &c.root, None, Some(&env));
}
