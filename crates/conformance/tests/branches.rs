//! Conformance: coordination between branches through git alone (spec/cli.md "mascc branch";
//! spec/store.md §8 "Branch summaries").
//!
//! Two levels. The inner level is what mascc does on one machine: agents in worktrees landing into a base branch, which
//! may be any branch (`feature/alice`), not only `main`. The outer level is people, each with an inner level, on
//! branches of one shared repository: a branch publishes a summary of what its commits read and wrote
//! (`refs/mascc/obs/<branch>`), other machines fetch it and tell their own inner agents what concerns them, and a
//! branch is checked against `main` before it lands there.
//!
//! The outer tests simulate two machines on one host: separate clones of one shared bare remote, each with its own
//! HOME, state directory and `MASCC_MACHINE`. There is no `mascc serve` and no token: only git.

use std::path::{Path, PathBuf};

use mascc_conformance::scenario::{commit_all, is_ancestor, land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

// ---------------------------------------------------------------- item 4: the inner target is any branch

/// Agents on worktrees of `feature/alice` land into it, sync from it, and `mascc status` shows it: nothing assumes
/// `main`.
#[test]
fn the_inner_level_lands_into_and_syncs_from_a_feature_branch() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    git(&sb.main, &["branch", "feature/alice"]);
    let a = sb.add_workspace_from("a", "feature/alice");
    let b = sb.add_workspace_from("b", "feature/alice");
    let alice_a = ClaudeAgent::new(&sb, "cc-a", &a);
    let alice_b = ClaudeAgent::new(&sb, "cc-b", &b);
    alice_b.read("pkg/geo.py");
    alice_b.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    alice_a.read("pkg/geo.py");
    alice_a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    alice_a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&a, "a: unit");
    sb.publish("a");
    let main_before = git(&sb.main, &["rev-parse", "main"]);
    let r = land(&sb, &a, NO_ARGS);
    assert_eq!(r.result, "landed", "{:#}", r.raw);
    assert_eq!(r.raw["target"], json!("feature/alice"), "{:#}", r.raw);
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main_before, "main did not move");
    assert!(git(&sb.main, &["show", "feature/alice:pkg/geo.py"]).contains("def area(w, h, unit)"));
    // b's next call merges feature/alice into its workspace and says so.
    let next = alice_b.read("README.md");
    assert!(is_ancestor(&b, "feature/alice", "HEAD"), "feature/alice is in b's workspace: {}", next.context);
    assert!(next.context.contains("feature/alice"), "the notice names the branch: {}", next.context);
    assert!(!next.context.contains("merged main"), "{}", next.context);
    // status names the target the work landed into.
    let st = sb.mascc(&["status"], &sb.main);
    assert_eq!(st.code, 0, "{}", st.stderr);
    assert!(st.stdout.contains("feature/alice"), "{}", st.stdout);
    let sj = sb.json(&["status", "--json"], &sb.main);
    assert!(to_json(&sj).contains("feature/alice"), "{}", to_json(&sj));
    // b's own check and landing target feature/alice too.
    let c = sb.json_codes(&["check", "--json"], &b, &[0, 1]);
    assert_eq!(c["target"], json!("feature/alice"), "{}", to_json(&c));
}

// ---------------------------------------------------------------- the outer level: two machines, one shared remote

const H: &str = "# helpers\n\n\ndef h0(x):\n    return x + 7\n\n\ndef h1(x):\n    return x * 3\n";
const M10: &str = "# module 10\nfrom lib.h import h0\n\n\ndef m10(x):\n    return x\n";
const OUTER_FILES: &[(&str, &str)] = &[("lib/__init__.py", ""), ("lib/h.py", H), ("lib/m10.py", M10), ("README.md", "# demo\n")];

/// One person's machine: its own HOME and state directory, its `MASCC_MACHINE`, and a clone of the shared remote
/// (`repo`, on the person's branch), with mascc set up in it.
struct Machine {
    name: String,
    author: String,
    home: PathBuf,
    repo: PathBuf,
}

impl Machine {
    fn env(&self) -> Vec<(String, String)> {
        vec![
            ("HOME".into(), self.home.s().into()),
            (env::HOME.into(), self.home.join(".mascc").s().into()),
            (env::MACHINE.into(), self.name.clone()),
        ]
    }
}

fn pairs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// Two (or more) machines with only a shared bare remote between them: no `mascc serve`, no token.
struct World {
    sb: Sandbox,
    remote: PathBuf,
}

impl World {
    fn new() -> World {
        let sb = Sandbox::with(RepoOptions::new().files(OUTER_FILES).workspaces(&[]).no_setup());
        let remote = sb.base.join("remote.git");
        git(&sb.base, &["clone", "-q", "--bare", sb.main.s(), remote.s()]);
        World { sb, remote }
    }

    /// A machine for `author`, its clone on a new branch `branch` pushed to the remote; mascc set up (no agent hooks).
    fn machine(&self, name: &str, author: &str, branch: &str, setup: bool) -> Machine {
        let home = self.sb.base.join(name).join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = self.sb.base.join(name).join("repo");
        git(&self.sb.base, &["clone", "-q", self.remote.s(), repo.s()]);
        let repo = repo.canonicalize().unwrap();
        git(&repo, &["checkout", "-q", "-b", branch]);
        git(&repo, &["push", "-q", "-u", "origin", branch]);
        let m = Machine { name: name.into(), author: author.into(), home, repo };
        if setup {
            let r = self.on(&m, &["setup", "--no-hooks"], &m.repo);
            assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        }
        m
    }

    fn on(&self, m: &Machine, args: &[&str], cwd: &Path) -> Run {
        self.sb.mascc_with(args, cwd, None, &pairs(&m.env()))
    }

    fn json(&self, m: &Machine, args: &[&str], cwd: &Path, codes: &[i32]) -> Value {
        let r = self.on(m, args, cwd);
        assert!(codes.contains(&r.code), "mascc {} on {} exited {}: {}{}", args.join(" "), m.name, r.code, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("mascc {} printed no JSON ({e}): {}{}", args.join(" "), r.stdout, r.stderr))
    }

    /// An inner worktree of `m`'s branch.
    fn worktree(&self, m: &Machine, name: &str) -> PathBuf {
        let dir = m.repo.parent().unwrap().join(format!("wt-{name}"));
        let from = git(&m.repo, &["symbolic-ref", "--short", "HEAD"]);
        git(&m.repo, &["worktree", "add", "-q", "-b", name, dir.s(), &from]);
        dir.canonicalize().unwrap()
    }

    fn agent<'a>(&'a self, m: &Machine, session: &str, cwd: &Path) -> ClaudeAgent<'a> {
        let mut a = ClaudeAgent::new(&self.sb, session, cwd);
        for (k, v) in m.env() {
            a = a.env(&k, &v);
        }
        a
    }

    /// Commit everything in `cwd` as the machine's person, with plain git.
    fn commit(&self, m: &Machine, cwd: &Path, msg: &str) -> String {
        git(cwd, &["add", "-A"]);
        let author = format!("{} <{}@example.com>", m.author, m.author.to_lowercase());
        git(cwd, &["commit", "-q", "--author", &author, "-m", msg]);
        git(cwd, &["rev-parse", "HEAD"])
    }

    fn land(&self, m: &Machine, wt: &Path) -> Value {
        let v = self.json(m, &["land", "--json"], wt, &[0, 1]);
        assert_eq!(v["results"][0]["result"], json!("landed"), "{v:#}");
        v
    }

    /// The remote's commit of a ref (None: it has none).
    fn remote_ref(&self, r: &str) -> Option<String> {
        let out = git(&self.sb.base, &["ls-remote", self.remote.s(), r]);
        out.split_whitespace().next().map(str::to_string)
    }

    /// A pull request merged on the git host: `branch` merged into main on the remote.
    fn merge_on_host(&self, branch: &str) {
        let host = self.sb.base.join(format!("host-{}", branch.replace('/', "-")));
        if !host.exists() {
            git(&self.sb.base, &["clone", "-q", self.remote.s(), host.s()]);
        }
        git(&host, &["fetch", "-q", "origin"]);
        git(&host, &["checkout", "-q", "main"]);
        git(&host, &["reset", "-q", "--hard", "origin/main"]);
        git(&host, &["merge", "-q", "--no-ff", "--no-edit", &format!("origin/{branch}")]);
        git(&host, &["push", "-q", "origin", "main"]);
    }
}

/// The outer level's scenario (docs/several-people.md): Alice's agent changes `h0`'s signature and lands into feature/alice; Alice pushes
/// and publishes. Bob's agent on feature/bob, which calls h0, is told after Bob's machine fetches, with the envelope;
/// nothing is said about Alice's uncommitted work. Bob's branch check against main fails once Alice's branch lands
/// in main, and passes after Bob updates.
#[test]
fn a_change_on_another_branch_reaches_the_inner_agent_that_uses_it_and_the_outer_check_follows_main() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    let bob = w.machine("m-bob", "Bob", "feature/bob", true);
    let a1 = w.worktree(&alice, "a1");
    let a2 = w.worktree(&alice, "a2");
    let b1 = w.worktree(&bob, "b1");

    // Bob's inner agent reads h0 and calls it in its open work (uncommitted).
    let bob_agent = w.agent(&bob, "sess-bob", &b1);
    bob_agent.read("lib/h.py");
    bob_agent.edit("lib/m10.py", "    return x\n", "    return h0(x) * 2\n");

    // Alice's agent changes h0's signature and lands it into feature/alice; another of her agents has uncommitted work.
    let alice_agent = w.agent(&alice, "sess-alice", &a1);
    alice_agent.read("lib/h.py");
    alice_agent.edit("lib/h.py", "def h0(x):\n    return x + 7", "def h0(x, y):\n    return x + y");
    w.commit(&alice, &a1, "h0 takes y");
    let landed = w.land(&alice, &a1);
    assert_eq!(landed["target"], json!("feature/alice"), "{landed:#}");
    let alice_two = w.agent(&alice, "sess-alice-2", &a2);
    alice_two.read("lib/m10.py");
    alice_two.edit("lib/m10.py", "def m10(x):", "def m10(x, z):");
    alice_two.edit("lib/h.py", "def h1(x):", "def h1(x, q):");

    // Alice pushes her branch and publishes its summary.
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    let p = w.json(&alice, &["branch", "publish", "--json"], &alice.repo, &[0]);
    assert_eq!(p["published"], json!(true), "{p:#}");
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice").as_deref(), p["commit"].as_str(), "the summary is on the remote");

    // The summary: what the branch's commits wrote (h0's signature), the reads of the work mascc recorded, nothing
    // of the uncommitted work.
    let summary: Value = serde_json::from_str(&git(&alice.repo, &["show", "refs/mascc/obs/feature/alice:summary.json"])).unwrap();
    assert_eq!(summary["format"], json!("mascc.branch-summary/1"));
    assert_eq!(summary["branch"], json!("feature/alice"));
    assert_eq!(summary["target"], json!("main"));
    assert_eq!(summary["readsKnown"], json!("all"), "{summary:#}");
    assert!(summary["commits"].as_array().unwrap().iter().all(|c| c["txn"].is_number()), "{summary:#}");
    let writes = summary["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 1, "only the landed commit's file: {summary:#}");
    assert_eq!(writes[0]["path"], json!("lib/h.py"));
    assert_eq!(writes[0]["source"], json!("store"));
    let syms = to_json(&writes[0]["symbols"]);
    assert!(syms.contains("\"qualname\":\"h0\"") && syms.contains("\"change\":\"signature\""), "{syms}");
    assert!(!to_json(&summary).contains("h1(x, q)") && !to_json(&summary).contains("m10(x, z)"), "no uncommitted work: {summary:#}");
    assert!(summary["reads"].as_array().unwrap().iter().any(|r| r["path"] == json!("lib/h.py")), "{summary:#}");

    // Rebuilt from history and the store, it is the same text; publishing again changes nothing.
    let shown = w.on(&alice, &["branch", "show", "--json"], &alice.repo);
    assert_eq!(shown.code, 0, "{}", shown.stderr);
    assert_eq!(shown.stdout, git_raw(&alice.repo, "refs/mascc/obs/feature/alice:summary.json"));
    git(&alice.repo, &["update-ref", "-d", "refs/mascc/obs/feature/alice"]);
    let again = w.json(&alice, &["branch", "publish", "--json"], &alice.repo, &[0]);
    assert_eq!(again["commit"], p["commit"], "the same summary is the same commit: {again:#}");
    assert_eq!(again["changed"], json!(false));

    // Bob's machine fetches: Bob's agent, whose open work calls h0, is told; nobody is told about Alice's
    // uncommitted work.
    let f = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert!(f["queued"].as_u64().unwrap_or(0) >= 1, "{f:#}");
    assert!(f["branches"].as_array().unwrap().iter().any(|b| b["branch"] == json!("feature/alice")), "{f:#}");
    assert!(!to_json(&f).contains("m10(x, z)") && !to_json(&f).contains("h1"), "{f:#}");
    let next = bob_agent.read("README.md");
    let text = next.context.clone();
    println!("Bob's agent was told:\n{text}");
    assert!(text.contains("Branch feature/alice (Alice) changed the signature of `h0`"), "who and what: {text}");
    assert!(text.contains("def h0(x, y)"), "{text}");
    assert!(text.contains("lib/m10.py line 6 calls `h0`"), "why you: {text}");
    assert!(text.contains("Their work: user Alice; last commit \"h0 takes y\"; committed on feature/alice, not on main."), "state: {text}");
    // Not on main yet: nothing Bob's agent built on changed; the two meet when both land.
    assert!(text.contains("Your change to lib/m10.py line 6 and theirs will be combined when both land"), "order: {text}");
    assert!(!text.contains("stale"), "{text}");
    assert!(text.contains("git fetch origin feature/alice") && text.contains("-- lib/h.py"), "what to do: {text}");
    assert!(!text.contains("m10(x, z)") && !text.contains("h1"), "nothing of Alice's uncommitted work: {text}");
    // Told once: a second fetch queues nothing new.
    let f2 = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert_eq!(f2["queued"], json!(0), "{f2:#}");
    // Bob sees it in status.
    let st = w.on(&bob, &["status"], &bob.repo);
    assert!(st.stdout.contains("Other branches") && st.stdout.contains("feature/alice (Alice)") && st.stdout.contains("h0"), "{}", st.stdout);
    let sj = w.json(&bob, &["status", "--json"], &bob.repo, &[0]);
    assert!(sj["otherBranches"]["branches"].as_array().is_some_and(|b| !b.is_empty()), "{sj:#}");

    // Bob's agent lands its work into feature/bob and Bob pushes. Main has nothing new: the branch check passes.
    w.commit(&bob, &b1, "m10 doubles h0");
    w.land(&bob, &b1);
    git(&bob.repo, &["push", "-q", "origin", "feature/bob"]);
    let c = w.json(&bob, &["branch", "check", "--json"], &bob.repo, &[0]);
    assert_eq!(c["result"], json!("pass"), "{c:#}");

    // Alice's branch lands in main (its pull request): Bob's branch check now fails for the stale call of h0, and
    // names Alice's branch.
    w.merge_on_host("feature/alice");
    let r = w.on(&bob, &["branch", "check", "--json"], &bob.repo);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    let c: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(c["result"], json!("fail"));
    let f = c["findings"].as_array().unwrap().iter().find(|f| f["level"] == json!("error")).cloned().expect("a blocking finding");
    assert_eq!((f["kind"].as_str(), f["path"].as_str(), f["symbol"].as_str()), (Some("write_skew"), Some("lib/m10.py"), Some("h0")), "{c:#}");
    assert_eq!(f["by"]["branch"], json!("feature/alice"), "{c:#}");
    assert!(c["landedMeanwhile"].as_array().unwrap().iter().any(|l| l["branch"] == json!("feature/alice")), "{c:#}");
    let text = w.on(&bob, &["branch", "check"], &bob.repo);
    assert_eq!(text.code, 1);
    assert!(text.stdout.contains("feature/alice (Alice)") && text.stdout.contains("blocking"), "{}", text.stdout);

    // Bob brings main in and updates the call: the check passes.
    git(&bob.repo, &["fetch", "-q", "origin"]);
    git(&bob.repo, &["merge", "-q", "--no-edit", "origin/main"]);
    let m10 = std::fs::read_to_string(bob.repo.join("lib/m10.py")).unwrap().replace("h0(x) * 2", "h0(x, 1) * 2");
    std::fs::write(bob.repo.join("lib/m10.py"), m10).unwrap();
    w.commit(&bob, &bob.repo, "m10: h0 takes y");
    git(&bob.repo, &["push", "-q", "origin", "feature/bob"]);
    let c = w.json(&bob, &["branch", "check", "--json"], &bob.repo, &[0]);
    assert_eq!(c["result"], json!("pass"), "{c:#}");
}

fn git_raw(cwd: &Path, spec: &str) -> String {
    let out = std::process::Command::new("git").args(["cat-file", "blob", spec]).current_dir(cwd).output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// A branch whose commits mascc did not record (plain git, no mascc set up on that machine) gets a summary from the
/// diff only, with its reads unknown, and still produces news for an inner agent that read what it changed.
#[test]
fn a_branch_made_with_plain_git_gets_a_diff_only_summary_and_still_produces_news() {
    let w = World::new();
    let carol = w.machine("m-carol", "Carol", "feature/carol", false);
    let bob = w.machine("m-bob", "Bob", "feature/bob", true);
    let b1 = w.worktree(&bob, "b1");
    let bob_agent = w.agent(&bob, "sess-bob", &b1);
    bob_agent.read("lib/h.py");
    bob_agent.edit("lib/m10.py", "    return x\n", "    return h0(x) * 2\n");

    // Carol renames h0 with plain git, pushes, and publishes (mascc is not set up on her machine).
    let h = std::fs::read_to_string(carol.repo.join("lib/h.py")).unwrap().replace("def h0(x):", "def h0_plus(x):");
    std::fs::write(carol.repo.join("lib/h.py"), h).unwrap();
    w.commit(&carol, &carol.repo, "rename h0");
    git(&carol.repo, &["push", "-q", "origin", "feature/carol"]);
    let p = w.json(&carol, &["branch", "publish", "--json"], &carol.repo, &[0]);
    assert_eq!(p["published"], json!(true), "{p:#}");
    let s: Value = serde_json::from_str(&git(&carol.repo, &["show", "refs/mascc/obs/feature/carol:summary.json"])).unwrap();
    assert_eq!(s["readsKnown"], json!("none"), "{s:#}");
    assert_eq!(s["reads"], json!([]));
    assert!(s["commits"].as_array().unwrap().iter().all(|c| c["txn"].is_null()), "{s:#}");
    assert_eq!(s["writes"][0]["source"], json!("diff"));
    assert!(to_json(&s["writes"][0]["symbols"]).contains("\"change\":\"removed\""), "{s:#}");

    let f = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert!(f["queued"].as_u64().unwrap_or(0) >= 1, "{f:#}");
    let text = bob_agent.read("README.md").context;
    assert!(text.contains("Branch feature/carol (Carol) removed or renamed `h0`"), "{text}");
    assert!(text.contains("lib/m10.py line 6 calls `h0`"), "{text}");
}

/// The outer check on a git host: a pre-receive hook (scripts/pre-receive-branch-check.sh) refuses a merge into main
/// of a branch that calls what main changed meanwhile, with no store and no `mascc setup` on the host.
#[test]
fn the_pre_receive_hook_refuses_a_stale_branch_merged_into_main() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", false);
    let bob = w.machine("m-bob", "Bob", "feature/bob", false);
    let h = std::fs::read_to_string(alice.repo.join("lib/h.py")).unwrap().replace("def h0(x):", "def h0(x, y):");
    std::fs::write(alice.repo.join("lib/h.py"), h).unwrap();
    w.commit(&alice, &alice.repo, "h0 takes y");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    let m10 = std::fs::read_to_string(bob.repo.join("lib/m10.py")).unwrap().replace("    return x\n", "    return h0(x) * 2\n");
    std::fs::write(bob.repo.join("lib/m10.py"), m10).unwrap();
    w.commit(&bob, &bob.repo, "m10 doubles h0");
    git(&bob.repo, &["push", "-q", "origin", "feature/bob"]);
    w.merge_on_host("feature/alice");

    // The host's hook: the script, with the mascc under test.
    let script = checkout().join("scripts/pre-receive-branch-check.sh");
    let hook = w.remote.join("hooks/pre-receive");
    let bin = w.sb.bin.join(" ");
    std::fs::write(&hook, format!("#!/bin/sh\nMASCC='{bin}' exec sh '{}'\n", script.s())).unwrap();
    std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(&hook).unwrap().permissions(), 0o755);
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let host = w.sb.base.join("host-feature-alice");
    git(&host, &["fetch", "-q", "origin"]);
    git(&host, &["merge", "-q", "--no-ff", "--no-edit", "origin/feature/bob"]);
    let push = std::process::Command::new("git").args(["push", "origin", "main"]).current_dir(&host).envs(w.sb.process_env(&[])).output().unwrap();
    let err = String::from_utf8_lossy(&push.stderr);
    assert!(!push.status.success(), "the host refused the stale branch: {err}");
    assert!(err.contains("h0") && err.contains("lib/m10.py"), "{err}");
    // Bob updates his branch; the same merge is accepted.
    git(&bob.repo, &["fetch", "-q", "origin"]);
    git(&bob.repo, &["merge", "-q", "--no-edit", "origin/main"]);
    let m10 = std::fs::read_to_string(bob.repo.join("lib/m10.py")).unwrap().replace("h0(x) * 2", "h0(x, 1) * 2");
    std::fs::write(bob.repo.join("lib/m10.py"), m10).unwrap();
    w.commit(&bob, &bob.repo, "m10: h0 takes y");
    git(&bob.repo, &["push", "-q", "origin", "feature/bob"]);
    git(&host, &["reset", "-q", "--hard", "origin/main"]);
    git(&host, &["fetch", "-q", "origin"]);
    git(&host, &["merge", "-q", "--no-ff", "--no-edit", "origin/feature/bob"]);
    let push = std::process::Command::new("git").args(["push", "origin", "main"]).current_dir(&host).envs(w.sb.process_env(&[])).output().unwrap();
    assert!(push.status.success(), "{}", String::from_utf8_lossy(&push.stderr));
}

/// The background fetch: in a repository that coordinates with other branches (a fetch or publish ran once), the hook
/// starts `mascc daemon --branches` when the last fetch is older than branches.fetch_interval; the news reaches the
/// agent at its next step. With the runner off, nothing is fetched; with `branches.fetch_interval: off`, neither.
#[test]
fn the_hook_starts_the_background_fetch_when_it_is_due() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", false);
    let bob = w.machine("m-bob", "Bob", "feature/bob", true);
    let b1 = w.worktree(&bob, "b1");
    let first = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert_eq!(first["queued"], json!(0), "{first:#}");
    let state = PathBuf::from(w.on(&bob, &["store", "path", "--dir"], &bob.repo).stdout.trim()).join("branches");
    assert!(state.join("news.json").exists());

    let h = std::fs::read_to_string(alice.repo.join("lib/h.py")).unwrap().replace("def h0(x):", "def h0(x, y):");
    std::fs::write(alice.repo.join("lib/h.py"), h).unwrap();
    w.commit(&alice, &alice.repo, "h0 takes y");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    assert_eq!(w.on(&alice, &["branch", "publish"], &alice.repo).code, 0);

    let bob_agent = w.agent(&bob, "sess-bob", &b1);
    bob_agent.read("lib/h.py");
    bob_agent.edit("lib/m10.py", "    return x\n", "    return h0(x) * 2\n");
    // The last fetch is new: nothing is due. Then it is old (its files are gone): with the runner off, still nothing.
    let quiet = bob_agent.read("README.md");
    assert!(!quiet.context.contains("feature/alice"), "{}", quiet.context);
    std::fs::remove_file(state.join("news.json")).unwrap();
    let _ = std::fs::remove_file(state.join("fetch.started"));
    let off = bob_agent.read("README.md");
    assert!(!off.context.contains("feature/alice") && !state.join("news.json").exists(), "MASCC_DAEMON=off: {}", off.context);
    // With the runner on (here in the foreground), the hook starts it; the next step delivers the news.
    // (PreToolUse starts it; the same call's PostToolUse, or the next step, delivers.)
    let sync = w.agent(&bob, "sess-bob", &b1).env(env::DAEMON, "sync");
    let now = sync.read("README.md");
    assert!(state.join("news.json").exists(), "the runner fetched");
    let next = sync.read("README.md");
    let told = format!("{}\n{}", now.context, next.context);
    assert!(told.contains("Branch feature/alice (Alice) changed the signature of `h0`"), "{told}");
    // Due again, but the policy turns it off.
    std::fs::remove_file(state.join("news.json")).unwrap();
    let _ = std::fs::remove_file(state.join("fetch.started"));
    let policy = PathBuf::from(w.on(&bob, &["store", "path", "--dir"], &bob.repo).stdout.trim()).join("policy.json");
    std::fs::write(&policy, r#"{"version": 1, "branches": {"fetch_interval": "off"}}"#).unwrap();
    sync.read("README.md");
    assert!(!state.join("news.json").exists(), "branches.fetch_interval off: no fetch");
}

// ---------------------------------------------------------------- which branches are sources (spec/cli.md "mascc branch")

impl World {
    /// What the pre-push git hook does when `m` pushes `branch`: `mascc branch publish --hook` with git's line.
    fn pre_push(&self, m: &Machine, branch: &str) -> Run {
        let sha = git(&m.repo, &["rev-parse", &format!("refs/heads/{branch}")]);
        let line = format!("refs/heads/{branch} {sha} refs/heads/{branch} {}\n", "0".repeat(40).replacen('0', "1", 1));
        let r = self.sb.mascc_with(&["branch", "publish", "--hook", "--remote", "origin"], &m.repo, Some(&line), &pairs(&m.env()));
        assert_eq!(r.code, 0, "the pre-push hook never fails the push: {}{}", r.stdout, r.stderr);
        r
    }

    /// Write `m`'s local policy (its state directory's policy.json).
    fn local_policy(&self, m: &Machine, policy: &str) {
        let dir = PathBuf::from(self.on(m, &["store", "path", "--dir"], &m.repo).stdout.trim());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("policy.json"), policy).unwrap();
    }

    /// Change h0's signature on `m`'s branch, commit and push it.
    fn change_h0(&self, m: &Machine, msg: &str) -> String {
        let h = std::fs::read_to_string(m.repo.join("lib/h.py")).unwrap().replace("def h0(x):", "def h0(x, y):");
        std::fs::write(m.repo.join("lib/h.py"), h).unwrap();
        let c = self.commit(m, &m.repo, msg);
        let branch = git(&m.repo, &["symbolic-ref", "--short", "HEAD"]);
        git(&m.repo, &["push", "-q", "origin", &branch]);
        c
    }

    /// An inner agent of `m` whose open work calls h0 (it read lib/h.py).
    fn h0_caller<'a>(&'a self, m: &Machine, session: &str) -> ClaudeAgent<'a> {
        let wt = self.worktree(m, &format!("wt-{session}"));
        let a = self.agent(m, session, &wt);
        a.read("lib/h.py");
        a.edit("lib/m10.py", "    return x\n", "    return h0(x) * 2\n");
        a
    }
}

fn mark_of(m: &Machine, branch: &str) -> Option<String> {
    let key = format!("branch.{branch}.masccPublish");
    git_ok(&m.repo, &["config", "--get", &key]).then(|| git(&m.repo, &["config", "--get", &key]))
}

fn branch_entry<'a>(fetch: &'a Value, branch: &str) -> Option<&'a Value> {
    fetch["branches"].as_array()?.iter().find(|b| b["branch"] == json!(branch))
}

fn not_shown(fetch: &Value) -> Vec<String> {
    fetch["notShown"].as_array().map(|a| a.iter().filter_map(|b| b.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// A branch nobody marked listens and is not a source: pushing it (the pre-push hook) and fetching publish nothing,
/// yet its agents are told what a source changed. The others' status shows it as not shown. Its landing check
/// against main still runs (it needs no summary).
#[test]
fn an_unmarked_branch_listens_and_is_not_a_source() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    let bob = w.machine("m-bob", "Bob", "feature/bob", true);
    let alice_agent = w.h0_caller(&alice, "sess-alice");

    // Bob's branch is a source (he said so); Alice's has no mark.
    w.change_h0(&bob, "h0 takes y");
    let p = w.json(&bob, &["branch", "publish", "--json"], &bob.repo, &[0]);
    assert_eq!((p["published"].clone(), p["intent"].clone()), (json!(true), json!("source")), "{p:#}");
    assert_eq!(mark_of(&bob, "feature/bob").as_deref(), Some("true"));

    // Alice pushes a commit: neither the pre-push hook nor a fetch publishes her branch.
    std::fs::write(alice.repo.join("README.md"), "# demo\n\nalice\n").unwrap();
    w.commit(&alice, &alice.repo, "readme");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    w.pre_push(&alice, "feature/alice");
    let f = w.json(&alice, &["branch", "fetch", "--json"], &alice.repo, &[0]);
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice"), None, "a listen-only branch publishes nothing: {f:#}");
    assert_eq!(mark_of(&alice, "feature/alice"), None);
    // She listens: her agent is told of Bob's change.
    assert!(f["queued"].as_u64().unwrap_or(0) >= 1, "{f:#}");
    let told = alice_agent.read("README.md").context;
    assert!(told.contains("Branch feature/bob (Bob) changed the signature of `h0`"), "{told}");
    let st = w.on(&alice, &["status"], &alice.repo);
    assert!(st.stdout.contains("this branch feature/alice") && st.stdout.contains("listen-only"), "{}", st.stdout);
    let sj = w.json(&alice, &["status", "--json"], &alice.repo, &[0]);
    assert_eq!(sj["otherBranches"]["intents"][0]["intent"], json!("listen-only"), "{sj:#}");

    // Bob sees her branch as not shown.
    let fb = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert!(branch_entry(&fb, "feature/alice").is_none() && not_shown(&fb).contains(&"feature/alice".to_string()), "{fb:#}");
    let st = w.on(&bob, &["status"], &bob.repo);
    assert!(st.stdout.contains("not shown") && st.stdout.contains("feature/alice"), "{}", st.stdout);

    // Its landing check runs all the same (the outer check needs no summary): Bob's branch lands in main first.
    w.merge_on_host("feature/bob");
    let c = w.json(&alice, &["branch", "check", "--json"], &alice.repo, &[0, 1]);
    assert_eq!(c["mergeBase"].as_str().map(str::len), Some(40), "{c:#}");
}

/// `mascc branch publish` makes a branch a source: its summary is built at once from all of its history (also the
/// commits pushed before), the mark is kept in git config, and from then on the pre-push hook keeps it up to date.
#[test]
fn publish_makes_a_branch_a_source_with_its_full_summary_at_once() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    let first = w.change_h0(&alice, "h0 takes y");
    std::fs::write(alice.repo.join("README.md"), "# demo\n\nalice\n").unwrap();
    let second = w.commit(&alice, &alice.repo, "readme");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    w.pre_push(&alice, "feature/alice");
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice"), None, "not a source yet");

    let p = w.json(&alice, &["branch", "publish", "--json"], &alice.repo, &[0]);
    assert_eq!(p["published"], json!(true), "{p:#}");
    assert_eq!(mark_of(&alice, "feature/alice").as_deref(), Some("true"));
    let s: Value = serde_json::from_str(&git(&alice.repo, &["show", "refs/mascc/obs/feature/alice:summary.json"])).unwrap();
    let commits: Vec<&str> = s["commits"].as_array().unwrap().iter().filter_map(|c| c["commit"].as_str()).collect();
    assert_eq!(commits, vec![first.as_str(), second.as_str()], "the whole history since main: {s:#}");
    let paths: Vec<&str> = s["writes"].as_array().unwrap().iter().filter_map(|x| x["path"].as_str()).collect();
    assert_eq!(paths, vec!["README.md", "lib/h.py"], "{s:#}");

    // A new push: the hook publishes the new tip.
    std::fs::write(alice.repo.join("lib/m10.py"), M10.replace("return x", "return x + 1")).unwrap();
    let third = w.commit(&alice, &alice.repo, "m10");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    w.pre_push(&alice, "feature/alice");
    let s: Value = serde_json::from_str(&git(&w.sb.base, &["--git-dir", w.remote.s(), "show", "refs/mascc/obs/feature/alice:summary.json"])).unwrap();
    assert_eq!(s["tip"], json!(third), "{s:#}");
}

/// `mascc branch private` unmarks a source and deletes its summary from the remote; it still listens, and neither
/// the hook nor a fetch publishes it again. The other machines stop showing it.
#[test]
fn private_removes_a_source() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    let bob = w.machine("m-bob", "Bob", "feature/bob", true);
    w.change_h0(&alice, "h0 takes y");
    assert_eq!(w.on(&alice, &["branch", "publish"], &alice.repo).code, 0);
    let fb = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert!(branch_entry(&fb, "feature/alice").is_some(), "{fb:#}");

    let r = w.json(&alice, &["branch", "private", "--json"], &alice.repo, &[0]);
    assert_eq!((r["intent"].clone(), r["deleted"].clone()), (json!("private"), json!(true)), "{r:#}");
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice"), None, "deleted from the remote");
    assert_eq!(mark_of(&alice, "feature/alice").as_deref(), Some("false"));
    let text = w.on(&alice, &["branch", "private"], &alice.repo);
    assert!(text.stdout.contains("feature/alice is private") && text.stdout.contains("had no summary"), "{}", text.stdout);

    std::fs::write(alice.repo.join("README.md"), "# demo\n\nalice\n").unwrap();
    w.commit(&alice, &alice.repo, "readme");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    w.pre_push(&alice, "feature/alice");
    w.json(&alice, &["branch", "fetch", "--json"], &alice.repo, &[0]);
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice"), None, "not published again");

    let fb = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert!(branch_entry(&fb, "feature/alice").is_none() && not_shown(&fb).contains(&"feature/alice".to_string()), "{fb:#}");
}

/// A branch the policy names (`branches.publish`) is a source without a command: the pre-push hook publishes it, and
/// so does a fetch the first time it sees the branch on the remote with no summary.
#[test]
fn a_branches_publish_glob_makes_a_source_without_a_command() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    w.local_policy(&alice, r#"{"version": 1, "branches": {"publish": ["feature/*"]}}"#);
    let c = w.change_h0(&alice, "h0 takes y");
    w.pre_push(&alice, "feature/alice");
    assert!(w.remote_ref("refs/mascc/obs/feature/alice").is_some(), "the hook published it");
    assert_eq!(mark_of(&alice, "feature/alice"), None, "no mark: the policy says so");
    // The summary deleted on the remote (by hand): the next fetch publishes it again, at the remote's tip.
    git(&w.sb.base, &["--git-dir", w.remote.s(), "update-ref", "-d", "refs/mascc/obs/feature/alice"]);
    let f = w.json(&alice, &["branch", "fetch", "--json"], &alice.repo, &[0]);
    let s: Value = serde_json::from_str(&git(&w.sb.base, &["--git-dir", w.remote.s(), "show", "refs/mascc/obs/feature/alice:summary.json"])).unwrap();
    assert_eq!(s["tip"], json!(c), "{f:#}");
    let st = w.json(&alice, &["status", "--json"], &alice.repo, &[0]);
    let i = &st["otherBranches"]["intents"][0];
    assert_eq!((i["intent"].clone(), i["by"].clone(), i["glob"].clone()), (json!("source"), json!("policy"), json!("feature/*")), "{st:#}");
}

/// `branches.private` beats `branches.publish`: a branch both name never publishes, and a fetch deletes a summary it
/// had. The owner's mark is stronger than the policy: `mascc branch publish` makes it a source all the same.
#[test]
fn branches_private_beats_branches_publish() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/exp-1", true);
    w.change_h0(&alice, "h0 takes y");
    // Published before the policy said anything.
    assert_eq!(w.on(&alice, &["branch", "publish"], &alice.repo).code, 0);
    git(&alice.repo, &["config", "--unset", "branch.feature/exp-1.masccPublish"]);
    w.local_policy(&alice, r#"{"version": 1, "branches": {"publish": ["feature/*"], "private": ["feature/exp-*"]}}"#);
    w.pre_push(&alice, "feature/exp-1");
    let f = w.json(&alice, &["branch", "fetch", "--json"], &alice.repo, &[0]);
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/exp-1"), None, "the fetch deleted it: {f:#}");
    let st = w.json(&alice, &["status", "--json"], &alice.repo, &[0]);
    let i = &st["otherBranches"]["intents"][0];
    assert_eq!((i["intent"].clone(), i["glob"].clone()), (json!("private"), json!("feature/exp-*")), "{st:#}");
    // The owner's word beats the policy.
    let p = w.json(&alice, &["branch", "publish", "--json"], &alice.repo, &[0]);
    assert_eq!(p["published"], json!(true), "{p:#}");
    w.pre_push(&alice, "feature/exp-1");
    w.json(&alice, &["branch", "fetch", "--json"], &alice.repo, &[0]);
    assert!(w.remote_ref("refs/mascc/obs/feature/exp-1").is_some());
}

/// A source whose summary has not moved for `branches.dormant_after` (14 days) is dormant: the other machines get no
/// news from it, and status says so. A new push moves it: it is active again and its news arrives.
#[test]
fn a_dormant_source_gives_no_news_until_a_new_push_wakes_it() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    let bob = w.machine("m-bob", "Bob", "feature/bob", true);
    let bob_agent = w.h0_caller(&bob, "sess-bob");

    // Alice's change, committed 30 days ago, published.
    let h = std::fs::read_to_string(alice.repo.join("lib/h.py")).unwrap().replace("def h0(x):", "def h0(x, y):");
    std::fs::write(alice.repo.join("lib/h.py"), h).unwrap();
    git(&alice.repo, &["add", "-A"]);
    let old = format!("{} +0000", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 30 * 86_400);
    let out = std::process::Command::new("git")
        .args(["commit", "-q", "--author", "Alice <alice@example.com>", "-m", "h0 takes y"])
        .current_dir(&alice.repo)
        .envs(GIT_ENV.iter().copied())
        .env("GIT_AUTHOR_DATE", &old)
        .env("GIT_COMMITTER_DATE", &old)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    assert_eq!(w.on(&alice, &["branch", "publish"], &alice.repo).code, 0);

    let f = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert_eq!(branch_entry(&f, "feature/alice").map(|b| b["state"].clone()), Some(json!("dormant")), "{f:#}");
    assert_eq!(f["queued"], json!(0), "no news from a dormant source: {f:#}");
    assert!(!bob_agent.read("README.md").context.contains("feature/alice"));
    let st = w.on(&bob, &["status"], &bob.repo);
    assert!(st.stdout.contains("feature/alice (Alice)") && st.stdout.contains("dormant since"), "{}", st.stdout);

    // A longer branches.dormant_after: active.
    w.local_policy(&bob, r#"{"version": 1, "branches": {"dormant_after": "60d"}}"#);
    let f = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert_eq!(branch_entry(&f, "feature/alice").map(|b| b["state"].clone()), Some(json!("active")), "{f:#}");
    std::fs::remove_file(PathBuf::from(w.on(&bob, &["store", "path", "--dir"], &bob.repo).stdout.trim()).join("policy.json")).unwrap();
    // (That fetch told Bob's agent: take it, so that what follows is the wake-up's news alone.)
    bob_agent.read("README.md");

    // Alice pushes a new commit: the summary moves, the source wakes up, its news (h0 too) arrives.
    let bob2 = w.h0_caller(&bob, "sess-bob-2");
    std::fs::write(alice.repo.join("README.md"), "# demo\n\nalice\n").unwrap();
    w.commit(&alice, &alice.repo, "readme");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    w.pre_push(&alice, "feature/alice");
    let f = w.json(&bob, &["branch", "fetch", "--json"], &bob.repo, &[0]);
    assert_eq!(branch_entry(&f, "feature/alice").map(|b| b["state"].clone()), Some(json!("active")), "{f:#}");
    assert!(f["queued"].as_u64().unwrap_or(0) >= 1, "{f:#}");
    let told = bob2.read("README.md").context;
    assert!(told.contains("Branch feature/alice (Alice) changed the signature of `h0`"), "{told}");
}

/// An open pull request into the target makes a branch a source (`branches.pull_requests: gh`): here a fake `gh` on
/// the PATH answers (no network). It is stronger than the owner's `private`.
#[test]
fn an_open_pull_request_makes_a_source() {
    let w = World::new();
    let alice = w.machine("m-alice", "Alice", "feature/alice", true);
    let bin = w.sb.base.join("fake-gh");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    let answer = w.sb.base.join("gh-answer.json");
    std::fs::write(&gh, format!("#!/bin/sh\n# gh pr list --head <branch> --base <target> ...\necho \"$@\" >> '{}.args'\ncat '{}'\n", answer.s(), answer.s())).unwrap();
    std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(&answer, "[]\n").unwrap();
    let path = format!("{}:{}", bin.s(), safe_path());
    let env: Vec<(String, String)> = alice.env().into_iter().chain([("PATH".to_string(), path)]).collect();
    let on = |args: &[&str]| w.sb.mascc_with(args, &alice.repo, None, &pairs(&env));
    w.local_policy(&alice, r#"{"version": 1, "branches": {"pull_requests": "gh"}}"#);
    w.change_h0(&alice, "h0 takes y");

    // No pull request: listen-only.
    assert_eq!(on(&["branch", "fetch"]).code, 0);
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice"), None);
    // One is open: the next fetch publishes the summary.
    std::fs::write(&answer, r#"[{"number": 7, "url": "https://example.invalid/pull/7"}]"#).unwrap();
    assert_eq!(on(&["branch", "fetch"]).code, 0);
    assert!(w.remote_ref("refs/mascc/obs/feature/alice").is_some(), "an open pull request makes a source");
    let args = std::fs::read_to_string(format!("{}.args", answer.s())).unwrap();
    assert!(args.contains("pr list --head feature/alice --base main --state open"), "{args}");
    let st = w.json(&alice, &["status", "--json"], &alice.repo, &[0]);
    let i = &st["otherBranches"]["intents"][0];
    assert_eq!((i["by"].clone(), i["pullRequest"]["number"].clone()), (json!("pull-request"), json!(7)), "{st:#}");
    // `private` while it is open: marked, but still a source; nothing deleted.
    let r = on(&["branch", "private", "--json"]);
    let r: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!((r["intent"].clone(), r["deleted"].clone()), (json!("source"), json!(false)), "{r:#}");
    assert!(w.remote_ref("refs/mascc/obs/feature/alice").is_some());
    // Closed: the mark counts, and the next fetch deletes the summary.
    std::fs::write(&answer, "[]\n").unwrap();
    assert_eq!(on(&["branch", "fetch"]).code, 0);
    assert_eq!(w.remote_ref("refs/mascc/obs/feature/alice"), None);
}
