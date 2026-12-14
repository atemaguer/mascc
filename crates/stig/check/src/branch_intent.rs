//! Which branches are sources at the outer level (spec/cli.md "mascc branch").
//!
//! Every branch listens: it fetches the other branches' summaries and gets their news. A branch is a **source** (it
//! publishes its summary, so others are told what it changed) only when it intends to land into the target. Intent,
//! strongest first; the first that has an answer decides:
//!
//! 1. **A pull request** into the target is open. Asked of a [`PullRequests`] source: off by default; `gh` asks the
//!    GitHub CLI, with its own login (mascc holds no credentials). Only "open" is an answer: no pull request, or a
//!    source that can't tell, says nothing.
//! 2. **The owner's mark**: `mascc branch publish` (source) or `mascc branch private` (not a source), kept in this
//!    clone's git config as `branch.<branch>.masccPublish` (`true` / `false`). Git moves it with `git branch -m` and
//!    drops it with `git branch -D`; it is not pushed (it is the owner's word on the owner's machine).
//! 3. **The policy by name**: `branches.private` globs (never a source) beat `branches.publish` globs.
//!
//! Default: listen-only.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mascc_stig_core::policy::{branch_glob, BranchesPolicy};
use mascc_stig_git::git::{git, git_maybe};
use serde_json::{json, Value};

/// The git config key of the owner's mark for `branch`.
pub fn mark_key(branch: &str) -> String {
    format!("branch.{branch}.masccPublish")
}

/// The owner's mark: Some(true) after `mascc branch publish`, Some(false) after `mascc branch private`.
pub fn mark(cwd: &Path, branch: &str) -> Option<bool> {
    match git_maybe(cwd, &["config", "--bool", "--get", &mark_key(branch)])?.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Record the owner's mark (in the clone's own config: shared by its worktrees, never pushed).
pub fn set_mark(cwd: &Path, branch: &str, publish: bool) -> Result<(), String> {
    git(cwd, &["config", "--bool", &mark_key(branch), if publish { "true" } else { "false" }]).map(|_| ()).map_err(|e| e.to_string())
}

/// An open pull request of a branch into the target.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequest {
    pub number: Option<i64>,
    pub url: Option<String>,
}

/// Where mascc learns whether a branch has an open pull request into the target.
pub trait PullRequests {
    /// Some: one is open. None: none is, or this source can't tell (no tool, no login, no network).
    fn open(&self, cwd: &Path, branch: &str, target: &str) -> Option<PullRequest>;
}

/// `branches.pull_requests: off`: never asks.
pub struct NoPullRequests;

impl PullRequests for NoPullRequests {
    fn open(&self, _: &Path, _: &str, _: &str) -> Option<PullRequest> {
        None
    }
}

/// `branches.pull_requests: gh`: `gh pr list --head <branch> --base <target> --state open --json number,url --limit 1`
/// in the clone, with the GitHub CLI's own login. At most [`GhCli::TIMEOUT`]; a failure is "can't tell".
pub struct GhCli {
    pub program: String,
}

impl GhCli {
    pub const TIMEOUT: Duration = Duration::from_secs(10);
}

impl PullRequests for GhCli {
    fn open(&self, cwd: &Path, branch: &str, target: &str) -> Option<PullRequest> {
        let mut child = Command::new(&self.program)
            .args(["pr", "list", "--head", branch, "--base", target, "--state", "open", "--json", "number,url", "--limit", "1"])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("GH_PROMPT_DISABLED", "1")
            .spawn()
            .ok()?;
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if start.elapsed() < Self::TIMEOUT => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        let out = child.wait_with_output().ok()?;
        if !out.status.success() {
            return None;
        }
        parse_pull_requests(&out.stdout)
    }
}

/// gh's answer: a JSON array; its first element is the open pull request.
pub fn parse_pull_requests(out: &[u8]) -> Option<PullRequest> {
    let v: Value = serde_json::from_slice(out).ok()?;
    let first = v.as_array()?.first()?;
    Some(PullRequest { number: first["number"].as_i64(), url: first["url"].as_str().map(str::to_string) })
}

/// The pull request source the policy names.
pub fn pull_requests_of(policy: &BranchesPolicy) -> Box<dyn PullRequests> {
    match policy.pull_requests {
        "gh" => Box::new(GhCli { program: "gh".into() }),
        _ => Box::new(NoPullRequests),
    }
}

/// Why a branch is, or is not, a source.
#[derive(Debug, Clone, PartialEq)]
pub enum Why {
    PullRequest(PullRequest),
    Marked,
    MarkedPrivate,
    PublishGlob(String),
    PrivateGlob(String),
    /// Nothing says so: listen-only.
    Default,
}

/// A branch's intent.
#[derive(Debug, Clone, PartialEq)]
pub struct Intent {
    pub branch: String,
    pub source: bool,
    pub why: Why,
}

impl Intent {
    /// Explicitly not a source (the owner's `private`, or a `branches.private` glob), not merely by default.
    pub fn private(&self) -> bool {
        matches!(self.why, Why::MarkedPrivate | Why::PrivateGlob(_))
    }

    /// One line, plain words: `source: an open pull request into main (#7)`.
    pub fn words(&self, target: &str) -> String {
        match &self.why {
            Why::PullRequest(pr) => format!("source: an open pull request into {target}{}", pr.number.map(|n| format!(" (#{n})")).unwrap_or_default()),
            Why::Marked => "source: its owner ran `mascc branch publish`".into(),
            Why::MarkedPrivate => "private: its owner ran `mascc branch private`".into(),
            Why::PublishGlob(g) => format!("source: branches.publish has \"{g}\""),
            Why::PrivateGlob(g) => format!("private: branches.private has \"{g}\""),
            Why::Default => "listen-only: nothing says it will land (no pull request, mark or branches.publish glob)".into(),
        }
    }

    pub fn to_json(&self, target: &str) -> Value {
        let (by, glob, pr) = match &self.why {
            Why::PullRequest(pr) => ("pull-request", None, Some(json!({ "number": pr.number, "url": pr.url }))),
            Why::Marked => ("mark", None, None),
            Why::MarkedPrivate => ("mark", None, None),
            Why::PublishGlob(g) => ("policy", Some(g.clone()), None),
            Why::PrivateGlob(g) => ("policy", Some(g.clone()), None),
            Why::Default => ("default", None, None),
        };
        let state = if self.source {
            "source"
        } else if self.private() {
            "private"
        } else {
            "listen-only"
        };
        json!({ "branch": self.branch, "intent": state, "by": by, "glob": glob, "pullRequest": pr, "why": self.words(target) })
    }
}

/// Decide a branch's intent (the order above). `prs` is asked first, and only when it is not off.
pub fn decide(cwd: &Path, policy: &BranchesPolicy, prs: &dyn PullRequests, branch: &str, target: &str) -> Intent {
    let mk = |source, why| Intent { branch: branch.to_string(), source, why };
    if let Some(pr) = prs.open(cwd, branch, target) {
        return mk(true, Why::PullRequest(pr));
    }
    match mark(cwd, branch) {
        Some(true) => return mk(true, Why::Marked),
        Some(false) => return mk(false, Why::MarkedPrivate),
        None => {}
    }
    by_name(policy, branch).unwrap_or_else(|| mk(false, Why::Default))
}

/// The policy's answer by name alone: private globs beat publish globs.
pub fn by_name(policy: &BranchesPolicy, branch: &str) -> Option<Intent> {
    let mk = |source, why| Intent { branch: branch.to_string(), source, why };
    if let Some(g) = policy.private.iter().find(|g| branch_glob(g, branch)) {
        return Some(mk(false, Why::PrivateGlob(g.clone())));
    }
    policy.publish.iter().find(|g| branch_glob(g, branch)).map(|g| mk(true, Why::PublishGlob(g.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Option<i64>);
    impl PullRequests for Fake {
        fn open(&self, _: &Path, _: &str, _: &str) -> Option<PullRequest> {
            self.0.map(|n| PullRequest { number: Some(n), url: None })
        }
    }

    fn policy(publish: &[&str], private: &[&str]) -> BranchesPolicy {
        let mut p = mascc_stig_core::policy::default_policy().branches;
        p.publish = publish.iter().map(|s| s.to_string()).collect();
        p.private = private.iter().map(|s| s.to_string()).collect();
        p
    }

    fn repo() -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!("mascc-intent-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        git(&d, &["init", "-q"]).unwrap();
        d
    }

    #[test]
    fn strongest_first() {
        let d = repo();
        let p = policy(&["feature/*", "spike/keep"], &["spike/*"]);
        // Default: listen-only.
        let i = decide(&d, &p, &NoPullRequests, "topic", "main");
        assert_eq!((i.source, i.why.clone(), i.private()), (false, Why::Default, false));
        // The policy by name; private beats publish.
        assert_eq!(decide(&d, &p, &NoPullRequests, "feature/a", "main").why, Why::PublishGlob("feature/*".into()));
        let s = decide(&d, &p, &NoPullRequests, "spike/keep", "main");
        assert_eq!((s.source, s.why), (false, Why::PrivateGlob("spike/*".into())));
        // The owner's mark beats the policy.
        set_mark(&d, "spike/keep", true).unwrap();
        assert_eq!(decide(&d, &p, &NoPullRequests, "spike/keep", "main").why, Why::Marked);
        set_mark(&d, "feature/a", false).unwrap();
        let f = decide(&d, &p, &NoPullRequests, "feature/a", "main");
        assert_eq!((f.source, f.private()), (false, true));
        // An open pull request beats the mark.
        let pr = decide(&d, &p, &Fake(Some(7)), "feature/a", "main");
        assert!(pr.source);
        assert_eq!(pr.words("main"), "source: an open pull request into main (#7)");
        assert_eq!(pr.to_json("main")["by"], json!("pull-request"));
        // No pull request: the source says nothing.
        assert!(!decide(&d, &p, &Fake(None), "feature/a", "main").source);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn gh_answers() {
        assert_eq!(parse_pull_requests(br#"[{"number": 12, "url": "https://x/pull/12"}]"#), Some(PullRequest { number: Some(12), url: Some("https://x/pull/12".into()) }));
        assert_eq!(parse_pull_requests(b"[]"), None);
        assert_eq!(parse_pull_requests(b"not json"), None);
        // No such program: can't tell.
        assert_eq!(GhCli { program: "mascc-no-such-gh".into() }.open(Path::new("."), "a", "main"), None);
    }
}
