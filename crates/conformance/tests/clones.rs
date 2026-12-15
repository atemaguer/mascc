//! Workspaces of kind `clone`, whatever `MASCC_TEST_WORKSPACE_KIND` says: each test makes its own
//! clones of the repository's shared remote with `mascc workspace new --kind clone`. What only clones have:
//!
//! - a clone's news reaches the others only through its work-in-progress ref on the remote: with its directory gone
//!   after the ref was pushed, a peer is still warned, with the clone's code;
//! - a landing that loses the push race (the remote's branch moved between the validation and the push) is
//!   validated again against the new tip and lands;
//! - a clone whose fetch of the target is stale is told about a landing when its next hook event fetches it;
//! - the work-in-progress ref, `workspace list|show|remove`, `workspace publish`, and the shared remote;
//! - with a publish interval, the hook never waits for the network: a background process per clone publishes the
//!   writes (one push for the writes of an interval) and fetches the target; the end of a turn publishes before the
//!   hook answers.

use std::path::{Path, PathBuf};

use mascc_conformance::scenario::{commit_all, is_ancestor, land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

const GEOMETRY: &str =
    "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const AREA: &str = "def area(width, height):\n    return width * height";

/// A sandbox with no workspaces of its own, then clones a and b, which publish at every write (as in every sandbox of
/// a run with clones), whatever this run's kind.
fn with_clones(files: &[(&str, &str)]) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(files).workspaces(&[]).env(env::TEST_PUBLISH_INTERVAL_MS, "0"));
    sb.add_clone_from("a", "main");
    sb.add_clone_from("b", "main");
    sb
}

fn remote_of(sb: &Sandbox, name: &str) -> PathBuf {
    PathBuf::from(git(sb.wt(name), &["config", "--get", "remote.origin.url"]))
}

fn id_of(sb: &Sandbox, name: &str) -> String {
    git(sb.wt(name), &["config", "--get", "mascc.workspace"])
}

fn wip_of(sb: &Sandbox, name: &str) -> Option<String> {
    let out = git(&sb.main, &["ls-remote", remote_of(sb, name).to_str().unwrap(), &format!("refs/mascc/wip/{}", id_of(sb, name))]);
    out.split_whitespace().next().map(str::to_string)
}

#[test]
fn a_clone_is_a_workspace_of_kind_clone_with_its_own_git_directory_and_a_published_state() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    let a = sb.wt("a");
    assert!(a.join(".git").is_dir(), "its own clone, not a worktree");
    let shown = sb.json(&["workspace", "show", "--json"], &a);
    assert_eq!((shown["kind"].as_str(), shown["id"].as_str()), (Some("clone"), Some(id_of(&sb, "a").as_str())), "{shown}");
    assert_eq!(shown["head"].as_str().map(str::to_string), Some(git(&a, &["rev-parse", "HEAD"])), "its head, as published: {shown}");
    let rows = sb.sql("SELECT kind, locator, origin, branch FROM workspace WHERE kind = 'clone' ORDER BY locator", &[]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["locator"], json!(a.to_str().unwrap()));
    assert_eq!((rows[0]["origin"].as_str(), rows[0]["branch"].as_str()), (Some("mascc"), Some("a")));
    // Its first state is on the remote, and the remote has the target.
    assert!(wip_of(&sb, "a").is_some());
    let main = git(&sb.main, &["rev-parse", "main"]);
    assert!(git(&sb.main, &["ls-remote", remote_of(&sb, "a").to_str().unwrap(), "refs/heads/main"]).starts_with(&main));
    // Every clone of the repository shares one remote: another is refused.
    let other = sb.base.join("other.git");
    let r = sb.mascc(&["workspace", "new", "--kind", "clone", "c", "--remote", other.to_str().unwrap()], &sb.main);
    assert_eq!(r.code, 1, "{}", r.stdout);
    assert!(r.stderr.contains("share the remote"), "{}", r.stderr);
    // The list shows both kinds.
    let list = sb.json(&["workspace", "list", "--json"], &sb.main);
    let kinds: Vec<&str> = list.as_array().unwrap().iter().filter_map(|w| w["kind"].as_str()).collect();
    assert_eq!(kinds, ["git-worktree", "clone", "clone"], "{list}");
}

#[test]
fn a_write_is_published_at_once_and_an_unchanged_state_is_not_pushed_again() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let before = wip_of(&sb, "a").expect("published when made");
    alice.write("src/geometry.py", &GEOMETRY.replace("width * height", "height * width"));
    let after = wip_of(&sb, "a").expect("published");
    assert_ne!(before, after, "the write is published at the call's end");
    // The ref is a commit of the working tree, on no branch, whose parent is HEAD.
    git(&sb.main, &["fetch", "-q", remote_of(&sb, "a").to_str().unwrap(), &format!("refs/mascc/wip/{}", id_of(&sb, "a"))]);
    assert_eq!(git(&sb.main, &["rev-parse", &format!("{after}^")]), git(sb.wt("a"), &["rev-parse", "HEAD"]));
    assert!(git(&sb.main, &["show", &format!("{after}:src/geometry.py")]).contains("height * width"));
    assert!(git(&sb.main, &["log", "-1", "--format=%B", &after]).contains("Mascc-Status:\n|  M src/geometry.py"));
    // Nothing changed: nothing is pushed.
    alice.read("src/geometry.py");
    assert_eq!(wip_of(&sb, "a").as_deref(), Some(after.as_str()));
    let r = sb.mascc(&["workspace", "publish", "--json"], sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("\"reason\":\"unchanged\""), "{}", r.stdout);
    // A write without a hook is published by `mascc workspace publish`.
    sb.write_file(sb.wt("a"), "notes.txt", "hello\n");
    let r = sb.mascc(&["workspace", "publish", "--json"], sb.wt("a"));
    assert!(r.stdout.contains("\"published\":true"), "{}", r.stdout);
    assert_ne!(wip_of(&sb, "a").as_deref(), Some(after.as_str()));
    // Outside a clone, publish says so.
    let r = sb.mascc(&["workspace", "publish"], &sb.main);
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("not a clone"), "{}", r.stderr);
}

#[test]
fn inside_the_publish_interval_a_write_is_published_when_the_interval_ends() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    sb.set_env(env::TEST_PUBLISH_INTERVAL_MS, "1500");
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let first = wip_of(&sb, "a").expect("published when made");
    alice.write("src/geometry.py", &GEOMETRY.replace("width * height", "height * width"));
    // Published less than the interval ago (when the clone was made): later, by a background publisher.
    let t0 = std::time::Instant::now();
    let mut now = wip_of(&sb, "a");
    while now.as_deref() == Some(first.as_str()) && t0.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        now = wip_of(&sb, "a");
    }
    assert_ne!(now.as_deref(), Some(first.as_str()), "published within the interval and some slack");
}

#[test]
fn news_arrives_only_through_the_wip_ref_the_clone_s_directory_gone_peers_are_still_warned_with_its_code() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")]);
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &GEOMETRY.replace(AREA, "def area(width, height, unit):\n    return (width * height, unit)"));
    assert!(wip_of(&sb, "a").is_some());
    // Nothing of alice's is on this disk any more: only her published state, on the remote.
    std::fs::remove_dir_all(sb.wt("a")).unwrap();
    let ctx = bob.read("README.md").context;
    let items = warning_items(&ctx);
    let w = items.iter().find(|i| i.contains("src/geometry.py")).unwrap_or_else(|| panic!("a warning about alice's write: {ctx}"));
    assert!(w.contains("alice (workspace wt-a, branch a) changed the signature of area"), "{w}");
    assert!(ctx.contains("\n  Now: `def area(width, height, unit)`\n"), "her code, read from the ref: {ctx}");
    assert!(ctx.contains("\n  Returns: `return (width * height, unit)`\n"), "{ctx}");
    // `diff --uncommitted` shows her version too.
    let peek = sb.mascc(&argv![cmd::PEEK, "area"], sb.wt("b"));
    assert!(peek.stdout.contains("+def area(width, height, unit):"), "{}{}", peek.stdout, peek.stderr);
}

#[test]
fn a_landing_that_loses_the_push_race_is_validated_again_and_lands() {
    let sb = with_clones(FILES);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    commit_all(sb.wt("a"), "alice: colon");
    // Another lander's commit (README only), on no branch of the remote yet.
    let main = git(&sb.main, &["rev-parse", "main"]);
    let tree = git(&sb.main, &["rev-parse", "main^{tree}"]);
    sb.write_file(&sb.main, "README.md", "# demo, edited elsewhere\n");
    git(&sb.main, &["add", "README.md"]);
    let other_tree = git(&sb.main, &["write-tree"]);
    git(&sb.main, &["reset", "-q", "--hard"]);
    assert_ne!(tree, other_tree);
    let other = git(&sb.main, &["commit-tree", &other_tree, "-p", &main, "-m", "elsewhere"]);
    let remote = remote_of(&sb, "a");
    git(&sb.main, &["push", "-q", remote.to_str().unwrap(), &format!("{other}:refs/race/other")]);
    // The remote moves main to it the first time a push reaches it: after the landing read and validated main.
    let hook = remote.join("hooks/pre-receive");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\nif grep -q ' refs/heads/main$' && [ ! -f race-done ]; then touch race-done; env -u GIT_QUARANTINE_PATH git update-ref refs/heads/main {other} {main}; fi\nexit 0\n"),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((r.code, r.result.as_str()), (land::exit::LANDED, land::LANDED), "{}", pretty(&r.raw));
    let validated = r.raw["results"][0]["validatedAt"].as_array().cloned().unwrap_or_default();
    assert_eq!(validated, [json!(main), json!(other)], "validated against the tip it lost to, then the new one: {}", pretty(&r.raw));
    // The target has both, on the remote and in the main checkout, which follows it.
    let tip = git(&sb.main, &["rev-parse", "main"]);
    assert!(git(&sb.main, &["ls-remote", remote.to_str().unwrap(), "refs/heads/main"]).starts_with(&tip));
    assert!(is_ancestor(&sb.main, &other, &tip) && is_ancestor(&sb.main, &git(sb.wt("a"), &["rev-parse", "HEAD"]), &tip));
    assert_eq!(sb.read_file(&sb.main, "README.md"), "# demo, edited elsewhere\n", "the main checkout's files followed");
}

#[test]
fn a_push_the_remote_refuses_rejects_the_landing_and_names_the_remote() {
    let sb = with_clones(FILES);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    commit_all(sb.wt("a"), "alice: colon");
    let remote = remote_of(&sb, "a");
    let hook = remote.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nif grep -q ' refs/heads/main$'; then echo 'pushes to main are closed today' >&2; exit 1; fi\nexit 0\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let main = git(&sb.main, &["rev-parse", "main"]);
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((r.code, r.result.as_str()), (land::exit::REJECTED, land::REJECTED), "{}", pretty(&r.raw));
    let reason = r.reason.clone().unwrap_or_default();
    assert!(reason.contains("pushes to main are closed today") && reason.contains(remote.to_str().unwrap()), "{reason}");
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main, "nothing moved");
}

#[test]
fn a_clone_on_a_stale_fetch_is_told_after_its_next_hook_fetches_the_target() {
    let sb = with_clones(FILES);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    let stale = git_raw(&sb.wt("a"), &["rev-parse", "refs/remotes/origin/main"]);
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, "landed");
    let tip = git(&sb.main, &["rev-parse", "main"]);
    // Alice's clone hasn't fetched: it doesn't have the landing.
    assert_eq!(git_raw(&sb.wt("a"), &["rev-parse", "refs/remotes/origin/main"]), stale);
    assert!(!git_raw_ok(&sb.wt("a"), &["cat-file", "-e", &format!("{tip}^{{commit}}")]), "not in alice's clone yet");
    // Her next call fetches main, merges it in place (her uncommitted work kept) and says so.
    let next = alice.read("README.md");
    assert_eq!(git_raw(&sb.wt("a"), &["rev-parse", "refs/remotes/origin/main"]), tip, "fetched: {}", next.context);
    assert!(git_raw_ok(&sb.wt("a"), &["merge-base", "--is-ancestor", &tip, "HEAD"]), "merged: {}", next.context);
    assert!(warning_items(&next.context).iter().any(|i| i.contains("merged main")), "{}", next.context);
    assert!(sb.read_file(sb.wt("a"), "pkg/report.py").contains("def double(w, h):"), "her uncommitted work is kept");
    // Her published state has the merge: the coordinator reads it through the ref.
    let shown = sb.json(&["workspace", "show", id_of(&sb, "a").as_str(), "--json"], &sb.main);
    assert_eq!(shown["head"].as_str().map(str::to_string), Some(git_raw(&sb.wt("a"), &["rev-parse", "HEAD"])), "{shown}");
}

#[test]
fn a_clone_and_a_worktree_work_on_one_repository() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")]).workspaces(&[]).env(env::TEST_PUBLISH_INTERVAL_MS, "0"));
    sb.add_worktree_from("a", "main");
    sb.add_clone_from("b", "main");
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.read("src/geometry.py");
    bob.write("src/geometry.py", &GEOMETRY.replace(AREA, "def area(width, height, unit):\n    return (width * height, unit)"));
    let ctx = alice.read("README.md").context;
    assert!(ctx.contains("bob (workspace wt-b, branch b) changed the signature of area"), "the worktree is warned about the clone: {ctx}");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, "landed");
    assert!(sb.read_file(&sb.main, "src/geometry.py").contains("unit"), "the main checkout follows the remote");
    // The worktree lands through the same target: the remote's branch.
    alice.write("README.md", "# demo, by alice\n");
    commit_all(sb.wt("a"), "alice: readme");
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(r.result, "landed", "{}", pretty(&r.raw));
    let tip = git(&sb.main, &["rev-parse", "main"]);
    assert!(git(&sb.main, &["ls-remote", remote_of(&sb, "b").to_str().unwrap(), "refs/heads/main"]).starts_with(&tip));
}

#[test]
fn removing_a_clone_deletes_its_wip_ref_and_directory_and_keeps_a_branch_with_work() {
    let sb = with_clones(FILES);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    commit_all(sb.wt("a"), "alice: colon");
    alice.read("README.md"); // published after the commit
    let id = id_of(&sb, "a");
    let remote = remote_of(&sb, "a");
    let r = sb.mascc(&["workspace", "remove", &id, "--json"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["branchKept"], json!("a"), "{v}");
    assert!(!sb.wt("a").exists());
    assert_eq!(git(&sb.main, &["ls-remote", remote.to_str().unwrap(), &format!("refs/mascc/wip/{id}")]), "");
    let rows = sb.sql("SELECT removed_at FROM workspace WHERE id = ?", &[json!(id)]);
    assert!(rows[0]["removed_at"].is_i64(), "{rows:?}");
    // b has nothing beyond main: its branch goes too.
    let r = sb.mascc(&["workspace", "remove", sb.wt("b").to_str().unwrap(), "--json"], &sb.main);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["branchDeleted"], json!("b"), "{v}");
}

#[test]
fn the_sdk_registers_a_clone_a_harness_made_with_plain_git() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    let remote = remote_of(&sb, "a");
    let dir = sb.base.join("wt-h");
    git(&sb.base, &["clone", "-q", remote.to_str().unwrap(), dir.to_str().unwrap()]);
    git(&dir, &["checkout", "-q", "-b", "h"]);
    let srv = Server::start(&sb, &[]);
    let c = srv.grpc();
    let locator = dir_str(&dir);
    let ws = c.ok("register", |mut s| async move { s.register_workspace(pb::RegisterWorkspaceRequest { workspace: Some(pb::WorkspaceLocator { kind: "clone".into(), locator }), owner: None, ..Default::default() }).await });
    assert_eq!(ws.kind, "clone");
    assert_eq!(ws.locator, dir.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(git(&dir, &["config", "--get", "mascc.workspace"]), ws.id);
    assert!(git(&sb.main, &["ls-remote", remote.to_str().unwrap(), &format!("refs/mascc/wip/{}", ws.id)]).len() > 40, "its state is published");
    // A clone of another remote is refused.
    let stray = sb.base.join("stray.git");
    git(&sb.base, &["init", "-q", "--bare", stray.to_str().unwrap()]);
    let other = sb.base.join("wt-x");
    git(&sb.base, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);
    git(&other, &["remote", "set-url", "origin", stray.to_str().unwrap()]);
    let locator = dir_str(&other);
    let e = c.call(|mut s| async move { s.register_workspace(pb::RegisterWorkspaceRequest { workspace: Some(pb::WorkspaceLocator { kind: "clone".into(), locator }), owner: None, ..Default::default() }).await });
    let err = e.expect_err("refused");
    assert_eq!(err.code(), "not-a-workspace", "{err:?}");
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn dir_str(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

/// git in a clone without the harness's fetch of the target first (to see what the clone itself has).
fn git_raw(cwd: &Path, args: &[&str]) -> String {
    let r = process::spawn(&argv!["git", args], cwd, None, Some(&git_env(None)));
    assert_eq!(r.code, 0, "git {args:?}: {}", r.stderr);
    r.stdout.trim().to_string()
}

fn git_raw_ok(cwd: &Path, args: &[&str]) -> bool {
    process::spawn(&argv!["git", args], cwd, None, Some(&git_env(None))).code == 0
}

// ---------------------------------------------------------------- the background process (an interval above 0)

/// The remote's pushes take `secs` each (a pre-receive hook that sleeps), and are counted: each push's ref updates go
/// to `<remote>/pushes.log`.
fn slow_remote(sb: &Sandbox, secs: u64) -> PathBuf {
    let r = remote_of(sb, "a");
    let hook = r.join("hooks/pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\ncat >> '{}'\nsleep {secs}\n", r.join("pushes.log").display())).unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    r
}

/// The text of `path` in clone `name`'s published state (None: not published, or no such file).
fn published_text(sb: &Sandbox, name: &str, path: &str) -> Option<String> {
    let oid = wip_of(sb, name)?;
    git_raw_ok(&sb.main, &["fetch", "-q", remote_of(sb, name).to_str().unwrap(), &format!("+refs/mascc/wip/{0}:refs/test/wip/{0}", id_of(sb, name))])
        .then(|| git_raw(&sb.main, &["show", &format!("{oid}:{path}")]))
}

/// Wait (up to `secs`) until `f` holds.
fn eventually(secs: u64, f: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    f()
}

#[test]
fn the_hook_does_not_wait_for_the_push_the_clone_s_background_process_publishes_the_write() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    sb.set_env(env::TEST_PUBLISH_INTERVAL_MS, "1000");
    slow_remote(&sb, 10);
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let unit = GEOMETRY.replace(AREA, "def area(width, height, unit):\n    return (width * height, unit)");
    let t0 = std::time::Instant::now();
    alice.write("src/geometry.py", &unit);
    // Each push takes 10 s: hooks that waited for one would take that long.
    assert!(t0.elapsed() < std::time::Duration::from_secs(8), "the hooks took {:?}", t0.elapsed());
    assert!(eventually(60, || published_text(&sb, "a", "src/geometry.py").as_deref() == Some(unit.trim_end())), "published by the background process");
}

#[test]
fn the_end_of_a_turn_publishes_before_the_hook_answers() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    sb.set_env(env::TEST_PUBLISH_INTERVAL_MS, "60000");
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let unit = GEOMETRY.replace(AREA, "def area(width, height, unit):\n    return (width * height, unit)");
    // Published less than the interval ago (when the clone was made): the write alone waits for the interval's end.
    alice.write("src/geometry.py", &unit);
    alice.stop();
    assert_eq!(published_text(&sb, "a", "src/geometry.py").as_deref(), Some(unit.trim_end()), "published when Stop answered");
}

#[test]
fn the_writes_of_one_interval_are_one_push() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    sb.set_env(env::TEST_PUBLISH_INTERVAL_MS, "3000");
    let remote = slow_remote(&sb, 0);
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let mut last = String::new();
    for i in 0..6 {
        last = format!("{GEOMETRY}\nN = {i}\n");
        alice.write("src/geometry.py", &last);
    }
    assert!(eventually(60, || published_text(&sb, "a", "src/geometry.py").as_deref() == Some(last.trim_end())), "the last write is published");
    let id = id_of(&sb, "a");
    let pushes = std::fs::read_to_string(remote.join("pushes.log")).unwrap_or_default().lines().filter(|l| l.contains(&id)).count();
    assert!((1..6).contains(&pushes), "6 writes, {pushes} pushes");
}

#[test]
fn the_background_process_fetches_the_target_the_hook_asked_for() {
    let sb = with_clones(FILES);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, "landed");
    let tip = git(&sb.main, &["rev-parse", "main"]);
    sb.set_env(env::TEST_PUBLISH_INTERVAL_MS, "500");
    // Her next call asks for the fetch; the background process makes it.
    alice.read("README.md");
    assert!(eventually(60, || git_raw(&sb.wt("a"), &["rev-parse", "refs/remotes/origin/main"]) == tip), "fetched by the background process");
}

// ---------------------------------------------------------------- the main checkout's copy of a clone's branch

#[test]
fn a_reader_of_a_clone_s_state_never_moves_its_branch_in_the_main_checkout_backwards() {
    let sb = with_clones(FILES);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    commit_all(sb.wt("a"), "alice: colon");
    alice.read("README.md"); // published after the commit
    let one = git_raw(&sb.wt("a"), &["rev-parse", "HEAD"]);
    bob.read("README.md"); // a reader: the main checkout's a follows the published HEAD
    assert_eq!(git(&sb.main, &["rev-parse", "refs/heads/a"]), one, "mirrored forward");

    // Someone brings a newer commit of a into the main checkout (a fetch or a push there) before the clone publishes it.
    let newer = git(&sb.main, &["commit-tree", &format!("{one}^{{tree}}"), "-p", &one, "-m", "alice: fetched before it was published"]);
    git(&sb.main, &["update-ref", "refs/heads/a", &newer]);
    bob.read("README.md");
    let r = sb.mascc(&["status"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(git(&sb.main, &["rev-parse", "refs/heads/a"]), newer, "a reader of the older published state leaves the newer commit");
    let log = sb.errors_log().unwrap_or_default();
    let said: Vec<&str> = log.lines().filter(|l| l.contains("the main checkout's a is at") && l.contains(&newer[..10])).collect();
    assert_eq!(said.len(), 1, "errors.log says so, once: {log}");
    assert!(said[0].contains("not moved back to") && said[0].contains(&format!("git update-ref refs/heads/a {one} {newer}")), "{log}");

    // The clone's own commit on top of it moves it forward again.
    git_raw(&sb.wt("a"), &["fetch", "-q", sb.main.to_str().unwrap(), "refs/heads/a"]);
    git_raw(&sb.wt("a"), &["merge", "-q", "--ff-only", &newer]);
    alice.edit("pkg/report.py", "return \"area: \"", "return \"area = \"");
    commit_all(sb.wt("a"), "alice: equals");
    alice.read("README.md");
    let two = git_raw(&sb.wt("a"), &["rev-parse", "HEAD"]);
    bob.read("README.md");
    assert_eq!(git(&sb.main, &["rev-parse", "refs/heads/a"]), two, "a fast-forward is mirrored");

    // The clone rewrites its own branch (an amend): the main checkout's a follows, since its old commit was the clone's.
    git_raw(&sb.wt("a"), &["commit", "-q", "--amend", "-m", "alice: equals, amended"]);
    alice.read("README.md");
    let amended = git_raw(&sb.wt("a"), &["rev-parse", "HEAD"]);
    assert_ne!(amended, two);
    bob.read("README.md");
    assert_eq!(git(&sb.main, &["rev-parse", "refs/heads/a"]), amended, "the clone's own rewrite is mirrored");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, "landed");
    assert!(is_ancestor(&sb.main, &amended, "main"), "the amended commit landed");
}

/// mascc's git hooks are in the main checkout's git directory, which a clone doesn't share: a clone gets the same
/// blocks in its own (`workspace new`, and `setup` for the clones that exist; `uninstall --git-hooks` removes them),
/// and a commit there publishes the clone and runs the coalesced check (spec/hooks.md).
#[test]
fn a_clone_has_masccs_git_hooks_and_its_commit_is_checked_after_it_is_published() {
    let sb = with_clones(&[("src/geometry.py", GEOMETRY)]);
    let hook = |name: &str| std::fs::read_to_string(sb.wt(name).join(".git").join("hooks").join("post-commit")).unwrap_or_default();
    assert!(!hook("a").contains("--coalesce"), "the checkout has no git hooks (setup --no-hooks): nor has its clone");
    let r = sb.mascc(&["setup", "--no-hooks", "--git-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("also in 2 clones"), "{}", r.stdout);
    for name in ["a", "b"] {
        assert!(hook(name).contains("check --all --warn --quiet --coalesce"), "{name}: {}", hook(name));
        assert!(!sb.wt(name).join(".git").join("hooks").join("post-checkout").exists(), "no post-checkout in a clone");
    }
    sb.add_clone_from("c", "main");
    assert!(hook("c").contains("check --all --warn --quiet --coalesce"), "a new clone gets them: {}", hook("c"));

    // A commit in a: the check that ran after it read the state it published, with the commit.
    let log = sb.store_path().parent().expect("the state directory").join("auto").join("check-main.log");
    std::fs::write(sb.wt("a").join("src/geometry.py"), GEOMETRY.replace("width * height", "height * width")).unwrap();
    // With the sandbox's environment, as an agent's git runs: its hook's mascc finds the sandbox's state directory.
    let ok = std::process::Command::new("git").args(["commit", "-q", "-am", "a: area"]).current_dir(sb.wt("a")).env_clear().envs(sb.process_env(&[])).status().expect("git");
    assert!(ok.success());
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::fs::read_to_string(&log).unwrap_or_default().lines().count() == 0 {
        assert!(std::time::Instant::now() < until, "no check ran after the clone's commit");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let wip = wip_of(&sb, "a").expect("published");
    assert_eq!(git(&sb.main, &["rev-parse", &format!("{wip}^1")]), head, "the state the check read has the commit");

    let r = sb.mascc(&["uninstall", "--git-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    for name in ["a", "b", "c"] {
        assert!(!hook(name).contains("mascc"), "{name}: {}", hook(name));
    }
}
