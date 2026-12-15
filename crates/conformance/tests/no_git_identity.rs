//! Conformance: mascc never needs a git identity of the user ([cli.md](../../../spec/cli.md) "Requirements"). A CI
//! runner, or a host's worker with a bare account and no `~/.gitconfig`, has none: git refuses to commit as that user.
//! The commits mascc makes on its own behalf (work in progress under `refs/mascc/`) are always `mascc
//! <mascc@localhost>`'s; those that go into the user's history (a landing's merge, the sync's merge into a workspace)
//! are the user's when git has an identity for them, else mascc's. Here mascc runs with no identity at all
//! ([`Sandbox::without_git_identity`]); the test's own commits (the agents') have one. The distributed sync's log and
//! work in progress: tests/distributed_sync.rs `a_host_with_no_git_identity_syncs_its_log_and_work_in_progress`.

use mascc_conformance::scenario::{land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use std::path::Path;

const MASCC: &str = "mascc <mascc@localhost>";

/// Author and committer of `rev`, as `name <email>`.
fn who(cwd: &Path, rev: &str) -> (String, String) {
    let out = git(cwd, &["log", "-1", "--format=%an <%ae>%n%cn <%ce>", rev]);
    let (a, c) = out.split_once('\n').unwrap();
    (a.to_string(), c.to_string())
}

#[test]
fn a_landing_and_the_sync_merge_with_masccs_identity_when_the_user_has_none() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    sb.without_git_identity();
    land_and_sync(&sb);
}

/// An email and no name is no identity either: git refuses it ("empty ident name"), so mascc does not take it for one.
#[test]
fn a_landing_and_the_sync_merge_with_masccs_identity_when_the_user_has_an_email_and_no_name() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    sb.with_git_email_only("u@example.com");
    land_and_sync(&sb);
}

fn land_and_sync(sb: &Sandbox) {
    let alice = ClaudeAgent::new(sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(sb, "cc-bob", sb.wt("b"));
    // Alice reads what Bob will change, and has a commit of her own: the sync's merge is a merge commit.
    alice.read("pkg/geo.py");
    alice.edit("pkg/shop.py", "return \"item\"", "return \"item: \"");
    alice.commit("alice: label");
    let alice_head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", "return w * h", "return h * w");
    bob.commit("bob: area, h first");

    // The landing's merge commit on main.
    let res = land(sb, sb.wt("b"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", to_json(&res.raw));
    let tip = git(&sb.main, &["rev-parse", "main"]);
    assert_eq!(who(&sb.main, &tip), (MASCC.to_string(), MASCC.to_string()), "the landing's merge");

    // The sync's merge of main into Alice's workspace, at her next step.
    alice.read("README.md");
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD^1"]), alice_head, "merged onto her commit");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD^2"]), tip, "main merged in");
    assert_eq!(who(&sb.wt("a"), &head), (MASCC.to_string(), MASCC.to_string()), "the sync's merge");
    assert_eq!(sb.errors_log(), None, "no error logged");
}

#[test]
fn a_clones_work_in_progress_is_published_as_masccs_when_the_user_has_no_identity() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]).env(env::TEST_PUBLISH_INTERVAL_MS, "0"));
    sb.without_git_identity();
    sb.add_clone_from("a", "main");
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    let remote = git(sb.wt("a"), &["config", "--get", "remote.origin.url"]);
    let id = git(sb.wt("a"), &["config", "--get", "mascc.workspace"]);
    let wip = format!("refs/mascc/wip/{id}");
    git(&sb.main, &["fetch", "-q", &remote, &format!("+{wip}:refs/test/wip")]);
    assert_eq!(who(&sb.main, "refs/test/wip"), (MASCC.to_string(), MASCC.to_string()), "the published state");
    let text = git(&sb.main, &["show", "refs/test/wip:pkg/geo.py"]);
    assert!(text.contains("unit"), "with the edit: {text}");
    assert_eq!(sb.errors_log(), None, "no error logged");
}
