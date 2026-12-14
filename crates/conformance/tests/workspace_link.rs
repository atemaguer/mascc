//! Conformance: a workspace whose git link is broken. A registered git worktree
//! whose `.git` file points to a git dir that is gone, a folder that is no longer a worktree of the repository (no
//! `.git`, or a repository of its own), a worktree whose branch is gone, or whose branch shares no history with the
//! target: sync, prepare and commit (the SDKs, through gRPC) fail with code `workspace-broken` and one sentence for a
//! person; `mascc land` and `mascc prepare` say the same sentence (exit 1; `--json`: `error.code`, or a rejected
//! result with `workspaceBroken`); the hook tells the agent. Never "merge-base: exit 1", never "the main checkout",
//! and nothing lands.

use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use serde_json::{json, Value};
use std::path::Path;

const FILES: &[(&str, &str)] = &[("src/app.py", "RATE = 3\n"), ("README.md", "# demo\n")];

/// How the link is broken.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Break {
    /// `<repo>/.git/worktrees/a` deleted (`git worktree prune` after a move, the repository re-cloned under it).
    GitdirMissing,
    /// The folder's `.git` removed and the folder made a repository of its own.
    OtherRepository,
    /// The folder's `.git` removed.
    NoGit,
    /// Its branch deleted (`update-ref -d`).
    BranchMissing,
    /// Its branch rebuilt on a root commit unrelated to main (as a race between a clone and a worktree can leave it).
    NoCommonHistory,
}

impl Break {
    fn why(self) -> &'static str {
        match self {
            Break::GitdirMissing => "gitdir_missing",
            Break::OtherRepository => "other_repository",
            Break::NoGit => "no_git",
            Break::BranchMissing => "branch_missing",
            Break::NoCommonHistory => "no_common_history",
        }
    }

    /// Words of its sentence.
    fn words(self) -> &'static str {
        match self {
            Break::GitdirMissing => "which is missing",
            Break::OtherRepository => "belongs to another repository",
            Break::NoGit => "it has no .git",
            Break::BranchMissing => "which no longer exists",
            Break::NoCommonHistory => "no history in common with main",
        }
    }

    /// The folder still names the repository: commands and hooks run in it can say what is wrong.
    fn says_in_the_folder(self) -> bool {
        matches!(self, Break::GitdirMissing | Break::BranchMissing | Break::NoCommonHistory)
    }
}

const ALL: [Break; 5] = [Break::GitdirMissing, Break::OtherRepository, Break::NoGit, Break::BranchMissing, Break::NoCommonHistory];

fn break_link(sb: &Sandbox, wt: &Path, how: Break) {
    match how {
        Break::GitdirMissing => std::fs::remove_dir_all(sb.main.join(".git").join("worktrees").join("wt-a")).unwrap(),
        Break::OtherRepository => {
            std::fs::remove_file(wt.join(".git")).unwrap();
            git(wt, &["init", "-q", "-b", "main"]);
        }
        Break::NoGit => std::fs::remove_file(wt.join(".git")).unwrap(),
        Break::BranchMissing => {
            git(&sb.main, &["update-ref", "-d", "refs/heads/a"]);
        }
        Break::NoCommonHistory => {
            git(wt, &["checkout", "-q", "--orphan", "a-root"]);
            git(wt, &["rm", "-rq", "--cached", "."]);
            sb.write_file(wt, "page.tsx", "export default function Page() {}\n");
            git(wt, &["add", "page.tsx"]);
            git(wt, &["commit", "-qm", "Initialize repository"]);
        }
    }
}

/// A sandbox with a server, worktree `a` begun through gRPC with work committed on it, then its link broken.
fn broken(how: Break) -> (Sandbox, Server, pb::TxnHandle, std::path::PathBuf) {
    let sb = own_server_sandbox(RepoOptions::new().files(FILES).workspaces(&[]));
    let wt = sb.add_worktree_from("a", "main");
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let t = g.begin(&wt, "alice", "s-alice");
    sb.write_file(&wt, "src/app.py", "RATE = 4\n");
    g.observe(&t, write_of("src/app.py", "RATE = 3\n", "RATE = 4\n")).unwrap();
    commit_all(&wt, "rate 4");
    // main moves, so that a sync has something to bring.
    sb.write_file(&sb.main, "README.md", "# demo, main\n");
    commit_all(&sb.main, "readme on main");
    break_link(&sb, &wt, how);
    (sb, s, t, wt)
}

fn check_sentence(how: Break, message: &str, wt: &Path) {
    assert!(message.contains(how.words()), "{how:?}: {message}");
    assert!(message.contains(&wt.to_string_lossy().into_owned()), "names the workspace: {message}");
    assert!(message.ends_with("so mascc can't sync or land it."), "one sentence: {message}");
    for not in ["merge-base", "exit 1", "main checkout", "fatal:"] {
        assert!(!message.contains(not), "{how:?}: {not:?} in {message}");
    }
}

#[test]
fn workspace_link_broken_sync_prepare_and_commit_fail_with_workspace_broken_and_one_sentence() {
    for how in ALL {
        let (sb, s, t, wt) = broken(how);
        let main_before = git(&sb.main, &["rev-parse", "main"]);
        let g = s.grpc();
        let (t1, t2, t3) = (t.clone(), t.clone(), t.clone());
        let sync = g.call(|mut c| async move { c.sync(pb::SyncRequest { txn: Some(t1) }).await }).expect_err("sync refuses");
        assert_eq!(sync.code(), "workspace-broken", "{how:?}: {sync:?}");
        assert_eq!(sync.status, tonic::Code::FailedPrecondition);
        check_sentence(how, &sync.error.message, &wt);
        let prep = g.call(|mut c| async move { c.prepare(pb::PrepareRequest { txn: Some(t2), target: None }).await }).expect_err("prepare refuses");
        assert_eq!(prep.code(), "workspace-broken", "{how:?}: {prep:?}");
        check_sentence(how, &prep.error.message, &wt);
        let commit = g.call(|mut c| async move { c.commit(pb::CommitRequest { txn: Some(t3), ..Default::default() }).await }).expect_err("commit refuses");
        assert_eq!(commit.code(), "workspace-broken", "{how:?}: {commit:?}");
        check_sentence(how, &commit.error.message, &wt);
        assert_eq!(git(&sb.main, &["rev-parse", "main"]), main_before, "{how:?}: nothing landed");
        drop(g);
        assert_eq!(s.stop(), Some(0));
    }
}

#[test]
fn workspace_link_broken_mascc_land_and_prepare_say_the_sentence_and_land_nothing() {
    for how in ALL {
        let (sb, s, _t, wt) = broken(how);
        drop(s);
        let main_before = git(&sb.main, &["rev-parse", "main"]);
        let txn = sb.sql("SELECT id FROM txn ORDER BY id DESC LIMIT 1", &[])[0]["id"].as_i64().unwrap().to_string();
        // From the main checkout, by its id: a rejected result that says why.
        let r = sb.mascc(&["land", "--txn", &txn, "--json"], &sb.main);
        assert_eq!(r.code, 1, "{how:?}: {}{}", r.stdout, r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).unwrap();
        let res = &v["results"][0];
        assert_eq!(res["result"], "rejected", "{how:?}: {res}");
        assert_eq!(res["workspaceBroken"], json!({ "code": "workspace-broken", "why": how.why() }), "{how:?}: {res}");
        check_sentence(how, res["reason"].as_str().unwrap(), &wt);
        assert_eq!(res["summary"], res["reason"], "the summary is the sentence");
        let r = sb.mascc(&["prepare", "--txn", &txn, "--json"], &sb.main);
        assert_eq!(r.code, 1, "{how:?}: {}{}", r.stdout, r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).unwrap();
        assert_eq!((v["error"]["code"].as_str(), v["error"]["why"].as_str()), (Some("workspace-broken"), Some(how.why())), "{how:?}: {v}");
        check_sentence(how, v["error"]["message"].as_str().unwrap(), &wt);
        // In the folder itself, when it still names the repository.
        if how.says_in_the_folder() {
            for cmd in ["land", "prepare"] {
                let r = sb.mascc(&[cmd, "--json"], &wt);
                assert_eq!(r.code, 1, "{how:?} {cmd}: {}{}", r.stdout, r.stderr);
                let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("{how:?} {cmd}: {}", r.stdout));
                assert_eq!(v["error"]["code"], "workspace-broken", "{how:?} {cmd}: {v}");
                check_sentence(how, v["error"]["message"].as_str().unwrap(), &wt);
                let text = sb.mascc(&[cmd], &wt);
                assert_eq!(text.code, 1);
                assert!(text.stderr.contains(how.words()) && !text.stderr.contains("not enabled"), "{how:?} {cmd}: {}", text.stderr);
            }
        }
        assert_eq!(git(&sb.main, &["rev-parse", "main"]), main_before, "{how:?}: nothing landed");
    }
}

#[test]
fn workspace_link_broken_the_hook_tells_the_agent_and_never_takes_the_folder_for_the_main_checkout() {
    for how in [Break::GitdirMissing, Break::BranchMissing] {
        let (sb, s, _t, wt) = broken(how);
        drop(s);
        let calls = sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"].as_i64().unwrap();
        let agent = ClaudeAgent::new(&sb, "s-claude", &wt);
        let p = agent.event("UserPromptSubmit", json!({ "prompt": "go on" }));
        assert!(p.context.contains(how.words()) && p.context.contains("tell the user"), "{how:?}: {}", p.context);
        assert!(!p.context.contains("main checkout"), "{}", p.context);
        // The first tool call of the session says it too; the next ones don't repeat it.
        let first = agent.write("notes.md", "a\n");
        assert!(first.context.contains(how.words()), "{how:?}: {}", first.context);
        let second = agent.write("notes.md", "b\n");
        assert!(!second.context.contains(how.words()), "{how:?}: {}", second.context);
        // Nothing of the folder is recorded as the repository's work.
        assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"].as_i64().unwrap(), calls, "{how:?}");
    }
}

#[test]
fn workspace_link_no_history_in_common_the_agent_is_told_at_the_sync_once_not_merge_base_exit_1() {
    // The policy names the target, as an embedder's does: a branch rebuilt on another root says nothing of where it was
    // made from.
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    mascc_conformance::sandbox_env::write_local_policy(&sb, &json!({ "target": "main" }));
    let wt = sb.add_worktree_from("a", "main");
    let agent = ClaudeAgent::new(&sb, "s-claude", &wt).env(env::DAEMON, "sync");
    agent.write("notes.md", "a\n");
    break_link(&sb, &wt, Break::NoCommonHistory);
    // Bob's work lands on main: the automatic sync at alice's next tool call would bring it in, and finds no history
    // in common.
    let b = sb.add_worktree_from("b", "main");
    sb.write_file(&b, "src/app.py", "RATE = 5\n");
    commit_all(&b, "bob: rate 5");
    assert_eq!(mascc_conformance::scenario::land(&sb, &b, mascc_conformance::scenario::NO_ARGS).result, "landed");
    let mut told = String::new();
    for i in 0..3 {
        let r = agent.write("page.tsx", &format!("export default function Page() {{ return {i} }}\n"));
        told.push_str(&r.context);
    }
    assert_eq!(told.matches("no history in common with main").count(), 1, "said once: {told}");
    assert!(!told.contains("merge-base"), "{told}");
    let skips = sb.sql("SELECT detail_json AS d FROM txn_event WHERE kind = 'refresh_skip'", &[]);
    assert!(
        skips.iter().any(|e| serde_json::from_str::<Value>(e["d"].as_str().unwrap()).unwrap()["reason"] == "workspace_broken"),
        "{skips:?}"
    );
    assert!(skips.iter().all(|e| !e["d"].as_str().unwrap().contains("merge-base")), "{skips:?}");
    // The landing check refuses it too, and main keeps only its own history.
    let main_before = git(&sb.main, &["rev-parse", "main"]);
    let r = sb.mascc(&["land", "--json"], &wt);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main_before);
}
