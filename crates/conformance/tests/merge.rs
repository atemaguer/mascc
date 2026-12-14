//! Bringing the integration branch into a workspace.
//! 1. A merge (or rebase) of main that the agent runs itself moves its work's base, also while it is stopped on a
//!    conflict: what came in from main is never the work's own change (warnings, `check` and its `writeSet`, the
//!    landing).
//! 2. "mascc will bring main into your workspace": either the merge happens at the next tool call, or that call says why
//!    it didn't and what to run.

use std::cell::RefCell;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use mascc_conformance::scenario::{commit_all, land, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("f.py", "def f(x):\n    return x\n"),
    ("g.py", "def g(x):\n    return x\n"),
    ("h.py", "def h(x):\n    return x\n"),
    ("README.md", "# demo\n"),
];

fn policy(sync: &str) -> Value {
    let mut p = policy_json(&[
        (policy::DEFAULT_ACTION, json!("warn")),
        (policy::BOUNDARIES, json!("manual")),
        (policy::LANDING_MODE, json!("manual")),
        (policy::SYNC, json!(sync)),
    ]);
    p["warn"] = json!({ "enabled": true, "max_per_delivery": 20, "uncommitted": true });
    p["landing"] = json!({ "scope": "whole" });
    p
}

/// A Claude Code agent that keeps what each of its calls delivered.
struct Agent<'a> {
    inner: ClaudeAgent<'a>,
    notes: RefCell<Vec<String>>,
}

impl<'a> Agent<'a> {
    fn new(sb: &'a Sandbox, session: &str, cwd: impl Into<std::path::PathBuf>) -> Self {
        Self::of(ClaudeAgent::new(sb, session, cwd))
    }

    fn of(inner: ClaudeAgent<'a>) -> Self {
        Agent { inner, notes: RefCell::new(Vec::new()) }
    }

    fn keep(&self, r: CallResult) -> CallResult {
        for c in [Some(&r.pre.context), r.post.as_ref().map(|p| &p.context)].into_iter().flatten() {
            if !c.is_empty() {
                self.notes.borrow_mut().push(c.clone());
            }
        }
        r
    }

    fn read(&self, rel: &str) -> CallResult {
        self.keep(self.inner.read(rel))
    }

    fn edit(&self, rel: &str, old: &str, new: &str) -> CallResult {
        self.keep(self.inner.edit(rel, old, new))
    }

    /// A git command the agent runs in its shell, allowed to stop on a conflict.
    fn git(&self, args: &[&str]) {
        let cwd = self.inner.cwd.clone();
        let r = self.inner.bash(&format!("git {}", args.join(" ")), || {
            let out = git_command(&cwd, args).output().expect("git");
            if out.status.success() {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            } else {
                format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr))
            }
        });
        self.keep(r);
    }

    fn len(&self) -> usize {
        self.notes.borrow().len()
    }

    /// What the calls from `from` on delivered.
    fn since(&self, from: usize) -> String {
        self.notes.borrow()[from..].join("\n")
    }
}

/// git as the harness runs it (its identity, HOME = the temp dir).
fn git_command(cwd: &Path, args: &[&str]) -> Command {
    kinds::before_git(cwd, args);
    let mut c = Command::new("git");
    c.args(args).current_dir(cwd).envs(GIT_ENV.iter().copied()).env("HOME", std::env::temp_dir());
    c
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

/// The work of the workspace `wt` in `check --live --json` (exit 0, or 1 for a blocking finding).
fn check_of(sb: &Sandbox, wt: &Path, args: &[&str]) -> Value {
    let j = sb.json_codes(&argv![cmd::CHECK, "--live", args], wt, &[0, 1]);
    let t = j["transactions"].as_array().and_then(|ts| ts.iter().find(|x| x["txn"]["workspace_root"] == wt.s()).cloned());
    t.unwrap_or_else(|| panic!("{}", to_json(&j)))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(|x| x.as_str().unwrap_or_default().to_string()).collect()).unwrap_or_default()
}

fn findings_at(c: &Value, path: &str) -> Vec<Value> {
    c["findings"].as_array().map(|fs| fs.iter().filter(|f| f["path"] == path).cloned().collect()).unwrap_or_default()
}

fn findings_naming_wt_a(c: &Value) -> Vec<Value> {
    c["findings"]
        .as_array()
        .map(|fs| fs.iter().filter(|f| f["message"].as_str().unwrap_or_default().contains("wt-a")).cloned().collect())
        .unwrap_or_default()
}

fn no_files_from_main() -> Regex {
    re(r"g\.py|\bg\b")
}

// ---------------------------------------------------------------- 1. a merge or rebase the agent runs itself moves its base

struct Scene<'a> {
    sb: &'a Sandbox,
    alice: Agent<'a>,
    carol: Agent<'a>,
    from: usize,
    carol_from: usize,
}

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]).policy(policy("off")))
}

/// alice (wt-a) changes f.py (and h.py when `conflict`); bob lands g.py and h.py (the same line of h.py: a conflict);
/// carol keeps changing g.py, uncommitted. Then alice brings main in herself.
fn scene<'a>(sb: &'a Sandbox, how: &str, conflict: bool) -> Scene<'a> {
    let alice = Agent::new(sb, "cc-alice", sb.wt("a"));
    let bob = Agent::new(sb, "cc-bob", sb.wt("b"));
    let carol = Agent::new(sb, "cc-carol", sb.wt("c"));
    alice.read("f.py");
    alice.edit("f.py", "return x", "return x + 1");
    if conflict {
        alice.read("h.py");
        alice.edit("h.py", "return x", "return x + 5");
    }
    commit_all(sb.wt("a"), "alice");
    carol.read("g.py");
    carol.edit("g.py", "return x", "return x * 3");
    bob.read("g.py");
    bob.edit("g.py", "return x", "return x - 2");
    bob.read("h.py");
    bob.edit("h.py", "return x", "return x - 5");
    commit_all(sb.wt("b"), "bob");
    assert_eq!(land(sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    let (from, carol_from) = (alice.len(), carol.len());
    if how == "merge" {
        alice.git(&["merge", "-q", "--no-edit", "main"]);
    } else {
        alice.git(&["rebase", "-q", "main"]);
    }
    Scene { sb, alice, carol, from, carol_from }
}

fn brought_in_main_is_not_hers(how: &str) {
    let sb = sandbox();
    let Scene { sb, alice, carol, from, carol_from } = scene(&sb, how, false);
    assert_eq!(git(sb.wt("a"), &["merge-base", "--is-ancestor", "main", "HEAD"]), "");
    alice.read("README.md");
    carol.edit("g.py", "return x * 3", "return x * 4");
    alice.read("README.md");
    assert!(!no_files_from_main().is_match(&alice.since(from)), "no warning about g.py");
    let c = check_of(sb, &sb.wt("a"), &[]);
    assert_eq!(strings(&c["writeSet"]), ["f.py"], "her write set: g.py came from main (spec/gaps.md U24)");
    assert!(strings(&c["coverage"]["unobservedWrites"]).is_empty());
    assert!(findings_at(&c, "g.py").is_empty());
    assert!(findings_naming_wt_a(&check_of(sb, &sb.wt("c"), &[])).is_empty(), "carol isn't told alice changes g.py");
    assert!(!carol.since(carol_from).contains("wt-a"), "nor warned at her calls");
    let res = land(sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", to_json(&res.raw));
    assert_eq!(git(&sb.main, &["diff", "--name-only", "HEAD~1", "HEAD"]), "f.py", "the landing brings f.py only");
}

fn stopped_on_a_conflict(how: &str) {
    let sb = sandbox();
    let Scene { sb, alice, carol, from, carol_from } = scene(&sb, how, true);
    let git_dir = git(sb.wt("a"), &["rev-parse", "--absolute-git-dir"]);
    assert!(Path::new(&git_dir).join(if how == "merge" { "MERGE_HEAD" } else { "rebase-merge" }).exists(), "a {how} in progress");
    assert!(re(r"(?m)^UU h\.py$").is_match(&git(sb.wt("a"), &["status", "--porcelain"])));
    alice.read("README.md");
    carol.edit("g.py", "return x * 3", "return x * 4");
    alice.read("README.md");
    assert!(!no_files_from_main().is_match(&alice.since(from)), "no warning about g.py");
    let c = check_of(sb, &sb.wt("a"), &["--all", "--warn"]);
    // Her own changes: f.py, and h.py (conflicted), measured from main, not from where she started.
    assert_eq!(strings(&c["writeSet"]), ["f.py", "h.py"]);
    assert!(findings_at(&c, "g.py").is_empty(), "{}", to_json(&c["findings"]));
    assert!(strings(&c["coverage"]["unobservedWrites"]).is_empty());
    assert!(findings_naming_wt_a(&check_of(sb, &sb.wt("c"), &[])).is_empty(), "carol isn't told alice changes g.py");
    carol.read("g.py");
    assert!(!carol.since(carol_from).contains("wt-a"), "nor warned at her calls");
    alice.read("README.md");
    assert!(!no_files_from_main().is_match(&alice.since(from)), "nor after `mascc check --warn`");
    // She resolves the conflict and finishes; the landing is judged on her own changes.
    fs::write(sb.wt("a").join("h.py"), "def h(x):\n    return x - 5 + 10\n").unwrap();
    git(sb.wt("a"), &["add", "h.py"]);
    if how == "merge" {
        git(sb.wt("a"), &["commit", "-q", "--no-edit"]);
    } else {
        let st = git_command(&sb.wt("a"), &["rebase", "--continue"])
            .env("GIT_EDITOR", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git rebase --continue");
        assert!(st.success(), "git rebase --continue");
    }
    assert_eq!(strings(&check_of(sb, &sb.wt("a"), &[])["writeSet"]), ["f.py", "h.py"], "the same after the resolution");
    let res = land(sb, sb.wt("a"), NO_ARGS);
    assert!(res.blocking.iter().all(|b| b["path"] != "g.py"));
    assert_eq!(res.result, land::LANDED, "{}", to_json(&res.raw));
}

// TS: 'git merge main: g.py, which came from main, is not alice's; her landing is judged on f.py'
#[test]
fn git_merge_main_g_py_which_came_from_main_is_not_alices_her_landing_is_judged_on_f_py() {
    brought_in_main_is_not_hers("merge");
}

// TS: 'git rebase main: g.py, which came from main, is not alice's; her landing is judged on f.py'
#[test]
fn git_rebase_main_g_py_which_came_from_main_is_not_alices_her_landing_is_judged_on_f_py() {
    brought_in_main_is_not_hers("rebase");
}

// TS: 'git merge main stopped on a conflict: until it is resolved, what main brings is not alice's either'
#[test]
fn git_merge_main_stopped_on_a_conflict_until_it_is_resolved_what_main_brings_is_not_alices_either() {
    stopped_on_a_conflict("merge");
}

// TS: 'git rebase main stopped on a conflict: until it is resolved, what main brings is not alice's either'
#[test]
fn git_rebase_main_stopped_on_a_conflict_until_it_is_resolved_what_main_brings_is_not_alices_either() {
    stopped_on_a_conflict("rebase");
}

// ---------------------------------------------------------------- 2. "will bring main into your workspace"

const H0: &str = "def h0(x):\n    return x + 7\n";
const H0_SCALE: &str = "def h0(x, scale):\n    return (x + 7) * scale\n";
const PKG: &[(&str, &str)] = &[
    ("pkg/__init__.py", ""),
    ("pkg/h0.py", H0),
    ("pkg/m10.py", "from pkg import h0\n\n\ndef f10(x):\n    return h0.h0(x) + 3\n"),
    ("pkg/other.py", "def other(x):\n    return x - 1\n"),
    ("README.md", "# demo\n"),
];

fn pkg_sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(PKG).policy(policy("auto")))
}

/// alice (wt-a) reads h0.py and is warned about bob's uncommitted change to it; bob lands it, and `mascc land` queues
/// alice's landed warning: "main now has … mascc will bring main into your workspace at the next step".
fn promised<'a>(sb: &'a Sandbox, env: &[(&str, &str)], alice_edits: bool) -> (Agent<'a>, String) {
    let mut a = ClaudeAgent::new(sb, "cc-alice", sb.wt("a"));
    for (k, v) in env {
        a = a.env(k, v);
    }
    let alice = Agent::of(a);
    let bob = Agent::new(sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/h0.py");
    alice.read("pkg/m10.py");
    bob.read("pkg/h0.py");
    bob.edit("pkg/h0.py", H0, H0_SCALE);
    bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    alice.read("pkg/h0.py"); // told about bob's uncommitted change
    if alice_edits {
        alice.edit("pkg/h0.py", "return x + 7", "return x + 8"); // the line bob changes, uncommitted
    }
    commit_all(sb.wt("b"), "h0: scale");
    assert_eq!(land(sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    // what the git hooks run after the landing (1 = a finding blocks)
    assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2);
    let held = sb.sql("SELECT message FROM notification WHERE json_extract(detail_json, '$.hold') = 'refresh'", &[]);
    assert!(
        held.iter().any(|h| h["message"].as_str().unwrap_or_default().contains("mascc will bring main into your workspace at the next step")),
        "{}",
        to_json(&json!(held))
    );
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    (alice, head)
}

fn couldnt(why: &str) -> Regex {
    re(&format!(
        r"main now has agent cc-bob's change to h0 \([^)]*\)\. mascc couldn't merge main into your workspace(?: yet)?: {why}; (?:it tries again at the next step, or )?run `git merge --autostash main`\."
    ))
}

// TS: 'the merge happens at the next call'
#[test]
fn the_merge_happens_at_the_next_call() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[], false);
    let from = alice.len();
    alice.read("README.md");
    assert_ne!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head);
    assert!(alice.since(from).contains("mascc merged main into this workspace"), "{}", alice.since(from));
    assert!(!re("will bring|couldn't merge").is_match(&alice.since(from)), "{}", alice.since(from));
}

// TS: 'the checkout is shared with another session that arrived since'
#[test]
fn the_checkout_is_shared_with_another_session_that_arrived_since() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[], false);
    Agent::new(&sb, "cc-carol", sb.wt("a")).read("README.md"); // a second session in alice's workspace
    let from = alice.len();
    alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not merged");
    assert!(couldnt("a checkout shared with another session").is_match(&alice.since(from)), "{}", alice.since(from));
    assert!(!alice.since(from).contains("will bring"), "{}", alice.since(from));
}

// TS: 'the hook had already used its time (the machine is busy)'
#[test]
fn the_hook_had_already_used_its_time_the_machine_is_busy() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[(env::HOOK_SPENT_MS, "0")], false);
    let from = alice.len();
    alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not merged");
    let why = r"this step's hook had already taken [\d.]+ s \(the machine is busy\), too long to merge within its time limit";
    assert!(couldnt(why).is_match(&alice.since(from)), "{}", alice.since(from));
    assert!(!alice.since(from).contains("will bring"), "{}", alice.since(from));
}

// TS: 'the merge could not finish within the time limit of the step'
#[test]
fn the_merge_could_not_finish_within_the_time_limit_of_the_step() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[(env::SYNC_BUDGET_MS, "0")], false);
    let from = alice.len();
    alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not merged");
    let why = r"it could not finish within the time limit of this step \(the machine is busy\)";
    assert!(couldnt(why).is_match(&alice.since(from)), "{}", alice.since(from));
}

// TS: "this agent's automation.sync is not auto (MASCC_SYNC)"
#[test]
fn this_agents_automation_sync_is_not_auto_mascc_sync() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[(env::SYNC, "advise")], false);
    let from = alice.len();
    alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not merged");
    assert!(couldnt("automation.sync is advise for this agent").is_match(&alice.since(from)), "{}", alice.since(from));
}

// TS: 'a merge is in progress in the workspace'
#[test]
fn a_merge_is_in_progress_in_the_workspace() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[], false);
    fs::write(Path::new(&git(sb.wt("a"), &["rev-parse", "--absolute-git-dir"])).join("MERGE_HEAD"), format!("{head}\n")).unwrap();
    let from = alice.len();
    alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not merged");
    let text = r"main now has agent cc-bob's change to pkg/h0\.py, pkg/m10\.py\. mascc couldn't merge main into your workspace yet: a merge is in progress in it; it tries again at the next step, or run `git merge --autostash main`\.";
    assert!(re(text).is_match(&alice.since(from)), "{}", alice.since(from));
    assert!(!alice.since(from).contains("will bring"), "{}", alice.since(from));
}

// TS: 'uncommitted changes in a file the merge touches'
#[test]
fn uncommitted_changes_in_a_file_the_merge_touches() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[], true);
    let from = alice.len();
    alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not merged");
    let text = r"mascc couldn't merge main into your workspace: the merge would conflict \([^)]*\) in pkg/h0\.py; run `git merge --autostash main`, resolve the conflicts, and update your calls\.";
    assert!(re(text).is_match(&alice.since(from)), "{}", alice.since(from));
    assert!(!alice.since(from).contains("will bring"), "{}", alice.since(from));
}

fn the_agent_merged_main_itself(ff: bool) {
    let sb = pkg_sandbox();
    let (alice, _head) = promised(&sb, &[], false);
    if !ff {
        fs::write(sb.wt("a").join("notes.txt"), "alice\n").unwrap();
        commit_all(sb.wt("a"), "notes");
    }
    git(sb.wt("a"), &["merge", "-q", "--no-edit", "main"]);
    let from = alice.len();
    alice.read("README.md");
    assert!(!re("will bring|couldn't merge").is_match(&alice.since(from)), "{}", alice.since(from));
}

// TS: 'the agent merged main itself (a fast-forward): the announcement is answered, not shown'
#[test]
fn the_agent_merged_main_itself_a_fast_forward_the_announcement_is_answered_not_shown() {
    the_agent_merged_main_itself(true);
}

// TS: 'the agent merged main itself (a merge commit): the announcement is answered, not shown'
#[test]
fn the_agent_merged_main_itself_a_merge_commit_the_announcement_is_answered_not_shown() {
    the_agent_merged_main_itself(false);
}

// TS: 'an earlier check of the same landing found it not relevant (a race under load, seeded): the announced merge still happens'
#[test]
fn an_earlier_check_of_the_same_landing_found_it_not_relevant_seeded_the_announced_merge_still_happens() {
    let sb = pkg_sandbox();
    let (alice, head) = promised(&sb, &[], false);
    // The hook judged this (tip, HEAD) before the landing's warning was queued: a refresh_skip row, written as a store
    // transaction (spec/store.md §5.1), as a hook racing the landing would have.
    let txns = sb.sql("SELECT id FROM txn_workspace WHERE locator = ? AND status = 'open'", &[json!(sb.wt("a").s())]);
    let txn = txns[0]["id"].clone();
    let detail = json!({
        "origin": "mascc", "target": "main", "tip": git(&sb.main, &["rev-parse", "main"]), "head": head,
        "reason": "not_relevant", "automatic": true, "access": 1_000_000_000, "changed": ["pkg/other.py"],
    });
    sb.seed1(
        "INSERT INTO txn_event (txn_id, kind, ts, detail_json) VALUES (?, 'refresh_skip', ?, ?)",
        vec![txn, json!(now_ms()), json!(to_json(&detail))],
    );
    let from = alice.len();
    alice.read("README.md");
    assert_ne!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "merged");
    assert!(alice.since(from).contains("mascc merged main into this workspace"), "{}", alice.since(from));
}

// ---------------------------------------------------------------- 3. what git brings in during a shell call is not the work's

/// Every file of the workspace `wt` (tracked and untracked, not ignored) with its blob id.
fn contents(wt: &Path) -> std::collections::BTreeMap<String, String> {
    let files = git(wt, &["ls-files", "-co", "--exclude-standard"]);
    files.lines().filter(|f| !f.is_empty()).map(|f| (f.to_string(), git(wt, &["hash-object", f]))).filter(|(_, h)| !h.is_empty()).collect()
}

impl Agent<'_> {
    /// A shell call: `run` does what `command` does; the response lists the files that changed under it, as Claude
    /// Code's bashEditDiff does (git's changes and the command's own alike).
    fn shell(&self, command: &str, run: impl FnOnce()) {
        let cwd = self.inner.cwd.clone();
        let r = self.inner.call("Bash", json!({ "command": command, "description": command }), || {
            let before = contents(&cwd);
            run();
            let after = contents(&cwd);
            let changed: Vec<&String> = after.keys().chain(before.keys()).filter(|f| before.get(*f) != after.get(*f)).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            json!({ "stdout": "", "stderr": "", "interrupted": false, "isImage": false, "bashEditDiff": { "changedFiles": changed } })
        });
        self.keep(r);
    }
}

fn written_by(sb: &Sandbox, wt: &Path) -> Vec<String> {
    let rows = sb.sql(
        "SELECT DISTINCT r.path AS path FROM access a JOIN call c ON c.id = a.call_id JOIN txn_workspace t ON t.id = c.txn_id
          JOIN resource r ON r.id = a.resource_id WHERE t.locator = ? AND t.status = 'open' AND a.mode = 'write' ORDER BY r.path",
        &[json!(wt.s())],
    );
    rows.iter().map(|r| r["path"].as_str().unwrap_or_default().to_string()).collect()
}

// A worker that rebased onto main, or merged main in, in a shell call was taken to
// have written every file main brought (Claude Code's bashEditDiff lists them): other works were warned about files it
// never touched. alice rebases, bob merges (a merge commit), erin merges (a fast-forward); none of them wrote g.py,
// which dan landed; carol, changing g.py, is warned about none of them, and their write sets, `mascc diff` and the
// landing agree.
#[test]
fn main_brought_in_by_a_shell_rebase_or_merge_is_not_the_works_write() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c", "d", "e"]).policy(policy("off")));
    let alice = Agent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = Agent::new(&sb, "cc-bob", sb.wt("b"));
    let carol = Agent::new(&sb, "cc-carol", sb.wt("c"));
    let dan = Agent::new(&sb, "cc-dan", sb.wt("d"));
    let erin = Agent::new(&sb, "cc-erin", sb.wt("e"));
    alice.read("f.py");
    alice.edit("f.py", "return x", "return x + 1");
    commit_all(sb.wt("a"), "alice");
    bob.read("h.py");
    bob.edit("h.py", "return x", "return x + 2");
    commit_all(sb.wt("b"), "bob");
    erin.read("README.md");
    erin.edit("README.md", "# demo", "# demo, by erin"); // uncommitted
    dan.read("g.py");
    dan.edit("g.py", "return x", "return x - 2");
    commit_all(sb.wt("d"), "dan");
    assert_eq!(land(&sb, sb.wt("d"), NO_ARGS).result, land::LANDED);

    let (a, b, e) = (sb.wt("a"), sb.wt("b"), sb.wt("e"));
    // alice's call also makes a file of her own: that one is hers.
    alice.shell("echo note > notes.txt && git rebase -q main 2>&1 | tail -1", || {
        fs::write(a.join("notes.txt"), "note\n").unwrap();
        git(&a, &["rebase", "-q", "main"]);
    });
    bob.shell("git merge --no-edit main 2>&1 | tail -3", || {
        git(&b, &["merge", "-q", "--no-edit", "main"]);
    });
    erin.shell("git merge --autostash main", || {
        git(&e, &["merge", "-q", "--autostash", "main"]);
    });
    for wt in [&a, &b, &e] {
        assert_eq!(git(wt, &["merge-base", "--is-ancestor", "main", "HEAD"]), "", "{} has main", wt.s());
    }
    assert_eq!(written_by(&sb, &a), ["f.py", "notes.txt"], "alice's writes");
    assert_eq!(written_by(&sb, &b), ["h.py"], "bob's writes");
    assert_eq!(written_by(&sb, &e), ["README.md"], "erin's writes");

    let carol_from = carol.len();
    carol.read("g.py");
    carol.edit("g.py", "return x", "return x * 3"); // carol is still on the old main
    carol.read("g.py");
    for who in ["wt-a", "wt-b", "wt-e"] {
        assert!(!carol.since(carol_from).contains(who), "carol is not warned about {who}: {}", carol.since(carol_from));
        let c = check_of(&sb, &sb.wt("c"), &[]);
        let named: Vec<&Value> = c["findings"].as_array().into_iter().flatten().filter(|f| f["message"].as_str().unwrap_or_default().contains(who)).collect();
        assert!(named.is_empty(), "{}", to_json(&json!(named)));
    }
    let diff = sb.mascc(&argv![cmd::PEEK, "g.py", "--name-only"], sb.wt("c"));
    assert!(!re("wt-a|wt-b|wt-e").is_match(&diff.stdout), "mascc diff: {}", diff.stdout);
    assert_eq!(strings(&check_of(&sb, &a, &[])["writeSet"]), ["f.py", "notes.txt"]);
    assert_eq!(strings(&check_of(&sb, &b, &[])["writeSet"]), ["h.py"]);
    assert_eq!(strings(&check_of(&sb, &e, &[])["writeSet"]), ["README.md"]);
    let status = sb.mascc(&argv![cmd::STATUS, "--json"], &sb.main);
    assert!(!status.stdout.contains("\"g.py\""), "mascc status: {}", status.stdout);
    git(&b, &["add", "-A"]);
    let res = land(&sb, &b, NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", to_json(&res.raw));
    assert_eq!(git(&sb.main, &["diff", "--name-only", "HEAD~1", "HEAD"]), "h.py", "bob's landing brings h.py only");
}
