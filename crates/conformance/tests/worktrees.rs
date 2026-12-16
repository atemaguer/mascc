//! Conformance: the workspaces mascc creates and the ones it adopts. `mascc worktree new` and
//! Claude Code's WorktreeCreate hook start a recorded workspace from the integration branch on a named branch, with a
//! copy of the local hooks (repaired, with the excludes); WorktreeRemove, the end of a session and `workspace prune`
//! remove the clean ones and keep the ones with work; `setup --workspaces` installs the two hooks. A workspace mascc
//! didn't create is adopted when it lands (a detached HEAD gets a branch), or rejected when it started from history the
//! target lacks.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

/// A Write tool call through the hooks, then a commit with plain git.
fn edit(sb: &Sandbox, session: &str, wt: &Path, rel: &str, content: &str) {
    ClaudeAgent::new(sb, session, wt).write(rel, content);
    commit_all(wt, &format!("{session}: {rel}"));
}

/// A field of an object: None when it is missing (JS `undefined`), so a missing field is not taken for a null one.
fn field(v: &Value, k: &str) -> Option<Value> {
    v.get(k).cloned()
}

/// Some fields of each object of a list (`list.map((x) => [x.a, x.b])`), missing ones as None.
fn fields(list: &Value, keys: &[&str]) -> Vec<Vec<Option<Value>>> {
    list.as_array().expect("a list").iter().map(|x| keys.iter().map(|k| field(x, k)).collect()).collect()
}

/// Expected rows, every field present.
fn rows(want: Value) -> Vec<Vec<Option<Value>>> {
    want.as_array().expect("rows").iter().map(|r| r.as_array().expect("a row").iter().cloned().map(Some).collect()).collect()
}

/// Lifecycle rows of one hook event: (session_id, detail) (the store, read-only).
fn lifecycle(sb: &Sandbox, event: &str) -> Vec<(Value, Value)> {
    sb.sql("SELECT session_id, detail_json FROM lifecycle WHERE event = ? ORDER BY id", &[json!(event)])
        .into_iter()
        .map(|x| {
            let detail: Value = serde_json::from_str(x["detail_json"].as_str().expect("detail_json")).expect("detail JSON");
            (x["session_id"].clone(), detail)
        })
        .collect()
}

/// A hook event as Claude Code sends it (no tool call). Raw: WorktreeCreate answers with a path, not JSON.
fn event(sb: &Sandbox, payload: Value) -> Run {
    let cwd = payload["cwd"].as_str().expect("a cwd").to_string();
    sb.mascc_with(cmd::HOOK, cwd, Some(&to_json(&payload)), &[(env::HOOK_MARKER, "1")])
}

/// The path WorktreeCreate printed: the last line of its stdout.
fn created_path(r: &Run) -> PathBuf {
    PathBuf::from(r.stdout.trim().split('\n').next_back().expect("a line"))
}

/// What Claude Code sends for a subagent with `isolation: "workspace"`: WorktreeCreate (no agent_id), then the
/// subagent's own events from the workspace.
fn subagent(sb: &Sandbox, session: &str, agent_id: &str, stop: bool) -> PathBuf {
    let created = event(
        sb,
        json!({"hook_event_name": "WorktreeCreate", "session_id": session, "cwd": sb.main.s(), "name": format!("agent-{agent_id}")}),
    );
    assert_eq!(created.code, 0, "{}", created.stderr);
    let wt = created_path(&created);
    event(
        sb,
        json!({"hook_event_name": "SubagentStart", "session_id": session, "agent_id": agent_id, "agent_type": "general-purpose", "cwd": wt.s()}),
    );
    if stop {
        event(
            sb,
            json!({"hook_event_name": "SubagentStop", "session_id": session, "agent_id": agent_id, "agent_type": "general-purpose", "cwd": wt.s()}),
        );
    }
    wt
}

fn has_branch(sb: &Sandbox, b: &str) -> bool {
    !git(&sb.main, &["branch", "--list", b]).is_empty()
}

fn land(sb: &Sandbox, wt: &Path) -> Value {
    sb.json_codes(cmd::LAND, wt, &[land::exit::LANDED, land::exit::REJECTED, land::exit::DEFERRED, land::exit::PARTIAL])
}

/// The first result of a `land --json` report.
fn first(res: &Value) -> &Value {
    &res["results"][0]
}

fn reason(r: &Value) -> String {
    r["reason"].as_str().unwrap_or("").to_string()
}

/// `worktree new <args> --json` in `cwd`: {path, branch, target, hooks}.
fn workspace_new(sb: &Sandbox, cwd: &Path, args: &[&str]) -> Value {
    let out = sb.mascc(&argv![cmd::WORKTREE, "new", args, "--json"], cwd);
    assert_eq!(out.code, 0, "{}", out.stderr);
    serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("worktree new printed no JSON ({e}): {}", out.stdout))
}

fn path_of(w: &Value) -> PathBuf {
    PathBuf::from(w["path"].as_str().expect("a path"))
}

/// The hooks a new workspace got, relative to it, sorted (`path.relative(w.path, f)`).
fn rel_hooks(w: &Value) -> Vec<String> {
    let root = path_of(w);
    let mut v: Vec<String> = w["hooks"]
        .as_array()
        .expect("hooks")
        .iter()
        .map(|f| {
            let f = Path::new(f.as_str().expect("a hook file"));
            f.strip_prefix(&root).map(|r| r.s().to_string()).unwrap_or_else(|_| f.s().to_string())
        })
        .collect();
    v.sort();
    v
}

fn read(f: impl AsRef<Path>) -> String {
    let f = f.as_ref();
    fs::read_to_string(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()))
}

fn no_workspaces() -> Sandbox {
    Sandbox::with(RepoOptions::new().workspaces(&[]))
}

fn is_match(re: &str, text: &str) -> bool {
    Regex::new(re).expect("regex").is_match(text)
}

// ---------------------------------------------------------------- mascc worktree new

// TS: 'copies the local hooks'
#[test]
fn workspace_new_copies_the_local_codex_hooks() {
    let sb = no_workspaces();
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "codex"], &sb.main).code, 0);
    let source = sb.main.join(".codex/hooks.json");
    let first = workspace_new(&sb, &sb.main, &["first"]);
    let copied = read(path_of(&first).join(".codex/hooks.json"));
    assert_eq!(copied, read(&source));
    // From that workspace, a copy of its hooks.
    let second = workspace_new(&sb, &path_of(&first), &["second"]);
    assert_eq!(read(path_of(&second).join(".codex/hooks.json")), copied);
}

// TS: 'restores the shared excludes for both agents, once'
#[test]
fn workspace_new_restores_the_shared_excludes_for_both_agents_once() {
    let sb = no_workspaces();
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--no-policy"], &sb.main).code, 0);
    let exclude = sb.main.join(".git").join("info").join("exclude");
    // An older installation may have hooks but no exclude rules.
    fs::write(&exclude, "# my rules\nnotes.txt\n").unwrap();
    let w = workspace_new(&sb, &sb.main, &["hooks"]);
    // Both agents' hooks, and Codex's sandbox block (written for this workspace's own git directory).
    assert_eq!(rel_hooks(&w), vec![".claude/settings.local.json", ".codex/config.toml", ".codex/hooks.json"]);
    assert!(is_match(r#"worktrees/hooks""#, &read(path_of(&w).join(".codex").join("config.toml"))));
    let once = read(&exclude);
    assert!(is_match(r"# mascc local hooks \(claude-code\)", &once), "{once}");
    assert!(is_match(r"# mascc local hooks \(codex\)", &once), "{once}");
    let again = workspace_new(&sb, &sb.main, &["hooks2"]);
    assert_eq!(rel_hooks(&again), rel_hooks(&w));
    assert_eq!(read(&exclude), once, "the excludes are not added twice");
    for root in [sb.main.clone(), path_of(&w), path_of(&again)] {
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
    }
    assert!(!sb.main.join(".gitignore").exists());
}

// TS: 'prune ignores untracked local hooks without excludes, but keeps a workspace with other files'
#[test]
fn workspace_prune_ignores_untracked_local_hooks_but_keeps_a_workspace_with_other_files() {
    let sb = no_workspaces();
    let create = |name: &str| {
        let w = path_of(&workspace_new(&sb, &sb.main, &[name]));
        for rel in [".claude/settings.local.json", ".codex/hooks.json"] {
            sb.write_file(&w, rel, "{}\n");
        }
        w
    };
    let clean = create("clean");
    let dirty = create("dirty");
    fs::write(dirty.join(".codex/notes.txt"), "draft\n").unwrap();
    let out = sb.mascc(&argv![cmd::WORKSPACE, "prune"], &sb.main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(!clean.exists());
    assert!(dirty.exists());
    assert!(is_match(r"1 changed or untracked file", &out.stdout), "{}", out.stdout);
}

// TS: 'creates a workspace from the integration branch, outside the repo, with hooks; landing goes back into it'
#[test]
fn workspace_new_creates_a_workspace_from_the_integration_branch_landing_goes_back_into_it() {
    let sb = no_workspaces();
    git(&sb.main, &["checkout", "-q", "-b", "feat"]);
    // Developing on feat: say so (the branch checked out is not the integration branch by itself).
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--target", "feat"], &sb.main).code, 0);
    let w = workspace_new(&sb, &sb.main, &["--task", "T-1"]);
    assert_eq!(w["branch"], "mascc/t-1");
    assert_eq!(w["target"], "feat");
    let wp = path_of(&w);
    assert!(!wp.s().starts_with(&format!("{}/", sb.main.s())), "outside the main checkout");
    assert_eq!(git(&wp, &["rev-parse", "HEAD"]), git(&sb.main, &["rev-parse", "feat"]));
    assert_eq!(w["hooks"].as_array().expect("hooks").len(), 1);
    assert!(is_match("mascc", &read(wp.join(".claude").join("settings.local.json"))));

    // The user goes back to main: the recorded integration branch still wins over the main workspace's branch.
    git(&sb.main, &["checkout", "-q", "main"]);
    edit(&sb, "alice", &wp, "src/new.py", "X = 1\n");
    let res = land(&sb, &wp);
    assert_eq!(res["target"], "feat");
    assert_eq!(first(&res)["result"], land::LANDED, "{}", reason(first(&res)));
    assert_eq!(git(&sb.main, &["show", "feat:src/new.py"]), "X = 1");
    assert_eq!(git(&sb.main, &["ls-tree", "--name-only", "main", "src/"]), "src/app.py", "main is untouched");

    let names = sb.json(&argv![cmd::WORKSPACE, "list"], &sb.main);
    assert_eq!(fields(&names, &["branch", "origin"]), rows(json!([["main", null], ["mascc/t-1", "mascc"]])));
    // A second workspace for the same task gets a free name.
    assert_eq!(workspace_new(&sb, &sb.main, &["--task", "T-1"])["branch"], "mascc/t-1-2");
}

// TS: 'refuses a directory inside the checkout'
#[test]
fn workspace_new_refuses_a_directory_inside_the_checkout() {
    let sb = no_workspaces();
    let out = sb.mascc(&argv![cmd::WORKTREE, "new", "x", "--dir", &sb.main.join("wt")], &sb.main);
    assert_eq!(out.code, 1);
    assert!(is_match("inside the worktree", &out.stderr), "{}", out.stderr);
}

// ---------------------------------------------------------------- Claude Code's WorktreeCreate / WorktreeRemove hooks

// TS: 'WorktreeCreate creates a recorded workspace from the integration branch and prints its path; WorktreeRemove keeps a branch with work'
#[test]
fn hooks_workspace_create_prints_its_path_workspace_remove_keeps_a_branch_with_work() {
    let sb = no_workspaces();
    git(&sb.main, &["checkout", "-q", "-b", "feat"]);
    let created = event(&sb, json!({"hook_event_name": "WorktreeCreate", "session_id": "s1", "cwd": sb.main.s(), "name": "bold-oak-a3f2"}));
    assert_eq!(created.code, 0, "{}", created.stderr);
    let wt_path = created_path(&created);
    assert!(wt_path.exists());
    assert_eq!(git(&wt_path, &["rev-parse", "--abbrev-ref", "HEAD"]), "mascc/bold-oak-a3f2");
    assert_eq!(git(&wt_path, &["rev-parse", "HEAD"]), git(&sb.main, &["rev-parse", "feat"]));
    let list = sb.json(&argv![cmd::WORKSPACE, "list"], &sb.main);
    let entry = list.as_array().expect("a list").iter().find(|w| w["path"] == wt_path.s());
    assert_eq!(entry.and_then(|e| field(e, "origin")), Some(json!("claude-code")));

    edit(&sb, "s1", &wt_path, "src/new.py", "X = 1\n");
    let removed = event(&sb, json!({"hook_event_name": "WorktreeRemove", "session_id": "s1", "cwd": sb.main.s(), "worktree_path": wt_path.s()}));
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    assert!(!wt_path.exists());
    assert!(has_branch(&sb, "mascc/bold-oak-a3f2"), "the branch is kept: it has a commit to land");

    // Both hook calls are in the store.
    let creates: Vec<Vec<Option<Value>>> = lifecycle(&sb, "WorktreeCreate")
        .iter()
        .map(|(s, d)| vec![Some(s.clone()), field(d, "workspace_path"), field(d, "branch")])
        .collect();
    assert_eq!(creates, vec![vec![Some(json!("s1")), Some(json!(wt_path.s())), Some(json!("mascc/bold-oak-a3f2"))]]);
    let removes: Vec<Vec<Option<Value>>> = lifecycle(&sb, "WorktreeRemove")
        .iter()
        .map(|(_, d)| vec![field(d, "workspace_path"), field(d, "branch_deleted"), field(d, "branch_kept")])
        .collect();
    assert_eq!(removes, vec![vec![Some(json!(wt_path.s())), Some(Value::Null), Some(json!("1 commit to land"))]]);
}

// TS: 'WorktreeRemove deletes the branch too when it has no commits beyond its base'
#[test]
fn hooks_workspace_remove_deletes_the_branch_too_when_it_has_no_commits() {
    let sb = no_workspaces();
    let wt_path = created_path(&event(&sb, json!({"hook_event_name": "WorktreeCreate", "session_id": "s1", "cwd": sb.main.s(), "name": "calm-fir"})));
    let removed = event(&sb, json!({"hook_event_name": "WorktreeRemove", "session_id": "s1", "cwd": sb.main.s(), "worktree_path": wt_path.s()}));
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    assert!(!wt_path.exists());
    assert!(!has_branch(&sb, "mascc/calm-fir"));
    let rows = lifecycle(&sb, "WorktreeRemove");
    assert_eq!(field(&rows[0].1, "branch_deleted"), Some(json!("mascc/calm-fir")));
}

// TS: "a subagent's clean workspace is removed with its branch when the session ends; one with work is kept"
#[test]
fn hooks_a_subagents_clean_workspace_is_removed_when_the_session_ends() {
    // Claude Code sends no WorktreeRemove when a subagent finishes (hooks docs; seen with 2.1.280).
    let sb = no_workspaces();
    // local scope: each new workspace gets a copy of the hooks
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--workspaces"], &sb.main).code, 0);
    let clean = subagent(&sb, "s1", "a1", true);
    assert!(clean.join(".claude").join("settings.local.json").exists(), "mascc's own untracked file is not the agent's work");
    let committed = subagent(&sb, "s1", "a2", true);
    edit(&sb, "s1/a2", &committed, "src/two.py", "TWO = 2\n");
    let dirty = subagent(&sb, "s1", "a3", true);
    fs::write(dirty.join("notes.txt"), "draft\n").unwrap();
    let running = subagent(&sb, "s1", "a4", false); // e.g. a background agent still at work after /clear
    let other = subagent(&sb, "s2", "b1", true); // another session's subagent

    // Only the session's end says none of its subagents will run there again: nothing goes before it.
    assert!(clean.exists());
    assert_eq!(event(&sb, json!({"hook_event_name": "SessionEnd", "session_id": "s1", "cwd": sb.main.s(), "reason": "other"})).code, 0);

    assert!(!clean.exists(), "the clean workspace is removed");
    assert!(!has_branch(&sb, "mascc/agent-a1"), "with its branch");
    for (wt, branch) in [(&committed, "mascc/agent-a2"), (&dirty, "mascc/agent-a3"), (&running, "mascc/agent-a4"), (&other, "mascc/agent-b1")] {
        assert!(wt.exists(), "{branch} is kept");
        assert!(has_branch(&sb, branch), "{branch} is kept");
    }
    let rows: Vec<Vec<Option<Value>>> = lifecycle(&sb, "WorkspaceCleanup")
        .iter()
        .map(|(s, d)| vec![Some(s.clone()), field(d, "branch"), field(d, "removed"), field(d, "reason")])
        .collect();
    let want = |s: &str, b: &str, removed: bool, reason: Value| vec![Some(json!(s)), Some(json!(b)), Some(json!(removed)), Some(reason)];
    assert_eq!(
        rows,
        vec![
            want("s1", "mascc/agent-a1", true, Value::Null),
            want("s1", "mascc/agent-a2", false, json!("1 commit to land")),
            want("s1", "mascc/agent-a3", false, json!("1 changed or untracked file")),
            want("s1", "mascc/agent-a4", false, json!("session s1/a4 is still in it")),
        ]
    );
    let list = sb.json(&argv![cmd::WORKSPACE, "list"], &sb.main);
    assert!(!list.as_array().expect("a list").iter().any(|w| w["path"] == clean.s()));
}

// TS: "the session's own workspace (claude --workspace) is left to Claude Code"
#[test]
fn hooks_the_sessions_own_workspace_is_left_to_claude_code() {
    let sb = no_workspaces();
    let wt = created_path(&event(&sb, json!({"hook_event_name": "WorktreeCreate", "session_id": "s1", "cwd": sb.main.s(), "name": "my-session"})));
    event(&sb, json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": wt.s(), "source": "startup"}));
    event(&sb, json!({"hook_event_name": "SessionEnd", "session_id": "s1", "cwd": wt.s(), "reason": "other"}));
    assert!(wt.exists());
    assert!(has_branch(&sb, "mascc/my-session"));
}

// TS: 'workspace prune removes the clean workspaces left over, and keeps the ones with work'
#[test]
fn hooks_workspace_prune_removes_the_clean_workspaces_left_over() {
    let sb = no_workspaces();
    // The session crashed: no SessionEnd.
    let clean = subagent(&sb, "s1", "a1", true);
    let committed = subagent(&sb, "s1", "a2", true);
    edit(&sb, "s1/a2", &committed, "src/two.py", "TWO = 2\n");
    let made = workspace_new(&sb, &sb.main, &["spare"]);

    let dry = sb.json(&argv![cmd::WORKSPACE, "prune", "--dry-run"], &sb.main);
    assert_eq!(
        fields(&dry, &["branch", "wouldRemove"]),
        rows(json!([["mascc/agent-a1", true], ["mascc/agent-a2", false], ["mascc/spare", true]]))
    );
    assert!(clean.exists(), "--dry-run removes nothing");

    let out = sb.mascc(&argv![cmd::WORKSPACE, "prune"], &sb.main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(is_match(r"removed .*agent-a1 \(mascc/agent-a1\)", &out.stdout), "{}", out.stdout);
    assert!(is_match(r"kept .*agent-a2 \(mascc/agent-a2\): 1 commit to land", &out.stdout), "{}", out.stdout);
    assert!(!clean.exists() && !has_branch(&sb, "mascc/agent-a1"));
    assert!(!path_of(&made).exists() && !has_branch(&sb, "mascc/spare"));
    assert!(committed.exists() && has_branch(&sb, "mascc/agent-a2"));
}

// TS: 'workspace prune --dry-run says when a workspace is already gone, as prune does'
#[test]
fn hooks_workspace_prune_dry_run_says_when_a_workspace_is_already_gone() {
    let sb = no_workspaces();
    let made = workspace_new(&sb, &sb.main, &["gone"]);
    fs::remove_dir_all(path_of(&made)).unwrap();

    let dry = sb.mascc(&argv![cmd::WORKSPACE, "prune", "--dry-run"], &sb.main);
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    assert!(is_match(r"would remove .*gone \(mascc/gone\): already gone \(only the record\)", &dry.stdout), "{}", dry.stdout);
    let json = sb.json(&argv![cmd::WORKSPACE, "prune", "--dry-run"], &sb.main);
    assert_eq!(fields(&json, &["branch", "wouldRemove", "reason"]), rows(json!([["mascc/gone", true, "already gone (only the record)"]])));

    let out = sb.mascc(&argv![cmd::WORKSPACE, "prune"], &sb.main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(is_match(r"removed .*gone \(mascc/gone\): already gone", &out.stdout), "{}", out.stdout);
}

// TS: "still creates the workspace in a repository where mascc is not enabled (the hook replaces Claude Code's own)"
#[test]
fn hooks_still_creates_the_workspace_where_mascc_is_not_enabled() {
    let sb = Sandbox::with(RepoOptions::new().workspaces(&[]).no_setup());
    let created = event(&sb, json!({"hook_event_name": "WorktreeCreate", "session_id": "s1", "cwd": sb.main.s(), "name": "quiet-elm"}));
    assert_eq!(created.code, 0, "{}", created.stderr);
    assert_eq!(git(created_path(&created), &["rev-parse", "--abbrev-ref", "HEAD"]), "mascc/quiet-elm");
    let repos = sb.mascc_home.join("repos");
    let stores: Vec<String> = if repos.exists() {
        fs::read_dir(&repos)
            .unwrap()
            .flatten()
            .filter(|d| d.path().join("state.db").exists())
            .map(|d| d.file_name().to_string_lossy().into_owned())
            .collect()
    } else {
        Vec::new()
    };
    assert_eq!(stores, Vec::<String>::new(), "mascc stays disabled: no store");
    assert_eq!(sb.json_codes(cmd::STATUS, &sb.main, &[0, 1])["enabled"], false);
}

// TS: 'setup --workspaces adds the hooks; a later setup keeps them; uninstall removes them'
#[test]
fn hooks_setup_workspaces_adds_the_hooks_a_later_setup_keeps_them_uninstall_removes_them() {
    let sb = no_workspaces();
    let file = sb.main.join(".claude").join("settings.local.json");
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--workspaces"], &sb.main).code, 0);
    let events = || -> Vec<String> {
        let v: Value = serde_json::from_str(&read(&file)).expect("JSON");
        v.get("hooks").and_then(Value::as_object).map(|h| h.keys().cloned().collect()).unwrap_or_default()
    };
    assert!(events().iter().any(|e| e == "WorktreeCreate") && events().iter().any(|e| e == "WorktreeRemove"));
    assert_eq!(sb.mascc(cmd::SETUP, &sb.main).code, 0);
    assert!(events().iter().any(|e| e == "WorktreeCreate"));
    assert_eq!(sb.mascc(cmd::UNINSTALL, &sb.main).code, 0);
    assert!(!file.exists() || !events().iter().any(|e| e == "WorktreeCreate"));
}

// ---------------------------------------------------------------- adopting workspaces mascc did not create

// TS: 'a detached HEAD (Codex) is put on a branch when it lands'
#[test]
fn adopting_a_detached_head_is_put_on_a_branch_when_it_lands() {
    let sb = no_workspaces();
    let wt = sb.base.join("codex-wt");
    git(&sb.main, &["worktree", "add", "-q", "--detach", wt.s(), "main"]);
    let real = wt.canonicalize().unwrap();
    edit(&sb, "codex", &real, "src/codex.py", "Y = 2\n");
    let res = land(&sb, &real);
    let r = first(&res);
    assert_eq!(r["result"], land::LANDED, "{}", reason(r));
    let adopted = r["adopted"].as_str().unwrap_or("");
    assert!(is_match(r"^mascc/txn-\d+$", adopted), "{adopted}");
    assert_eq!(json!(git(&real, &["rev-parse", "--abbrev-ref", "HEAD"])), r["adopted"], "later commits stay on the branch");
    assert_eq!(git(&sb.main, &["show", "main:src/codex.py"]), "Y = 2");
}

// TS: 'a workspace started from history the integration branch lacks is rejected, unless allowed'
#[test]
fn adopting_a_workspace_from_history_the_integration_branch_lacks_is_rejected_unless_allowed() {
    let sb = no_workspaces();
    git(&sb.main, &["checkout", "-q", "-b", "feat"]);
    // You develop on feat, and said so.
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--no-hooks", "--target", "feat"], &sb.main).code, 0);
    // Upstream moved on; Claude Code's default workspace base is the remote's default branch, not the branch you're on.
    git(&sb.main, &["checkout", "-q", "main"]);
    sb.write_file(&sb.main, "UPSTREAM.md", "upstream\n");
    commit_all(&sb.main, "upstream change");
    git(&sb.main, &["update-ref", "refs/remotes/origin/main", "main"]);
    git(&sb.main, &["checkout", "-q", "feat"]);
    let wt = sb.base.join("claude-wt");
    git(&sb.main, &["worktree", "add", "-q", "-b", "workspace-x", wt.s(), "origin/main"]);
    let real = wt.canonicalize().unwrap();
    edit(&sb, "alice", &real, "src/a.py", "A = 1\n");

    let res = land(&sb, &real);
    assert_eq!(res["target"], "feat");
    assert_eq!(first(&res)["result"], land::REJECTED);
    let why = reason(first(&res));
    assert!(is_match(r"created from origin/main, not feat: landing would also bring 1 commit", &why), "{why}");
    let list = sb.json(&argv![cmd::WORKSPACE, "list"], &sb.main);
    let entry = list.as_array().expect("a list").iter().find(|w| w["path"] == real.s());
    assert_eq!(entry.and_then(|e| field(e, "foreignBase")), Some(json!({"from": "origin/main", "commits": 1})));

    write_local_policy(&sb, &json!({"workspaces": {"foreign_base": "allow"}}));
    assert_eq!(first(&land(&sb, &real))["result"], land::LANDED);
}

// TS: "a workspace's own commits, made before mascc first saw it, are not foreign history"
#[test]
fn adopting_a_workspaces_own_commits_made_before_mascc_saw_it_are_not_foreign() {
    // Found in phase A: the TypeScript build excluded `refs/heads/<own>` from `--branches`, which git matches without
    // the prefix, so the branch's own commits counted as history "some other branch also has".
    let sb = Sandbox::with(RepoOptions::new().workspaces(&["a"]));
    let a = sb.wt("a");
    sb.write_file(&a, "src/early.py", "EARLY = 1\n");
    commit_all(&a, "before mascc saw this workspace");
    edit(&sb, "alice", &a, "src/later.py", "LATER = 2\n");
    let list = sb.json(&argv![cmd::WORKSPACE, "list"], &sb.main);
    let entry = list.as_array().expect("a list").iter().find(|w| w["path"] == a.s());
    assert_eq!(entry.and_then(|e| field(e, "foreignBase")), Some(Value::Null), "{}", to_json(&list));
    let res = land(&sb, &a);
    let r = first(&res);
    assert_eq!(r["result"], land::LANDED, "{}", reason(r));
    assert_eq!(git(&sb.main, &["show", "main:src/early.py"]), "EARLY = 1");
}

// TS: 'a workspace from the integration branch, landed by rebase and continued, is not foreign'
#[test]
fn adopting_a_workspace_landed_by_rebase_and_continued_is_not_foreign() {
    let sb = Sandbox::with(RepoOptions::new().workspaces(&["a"]));
    let a = sb.wt("a");
    write_local_policy(&sb, &json!({"landing": {"strategy": "rebase"}}));
    edit(&sb, "alice", &a, "src/one.py", "ONE = 1\n");
    // the target moves on, so the rebase landing rewrites alice's commit
    sb.write_file(&sb.main, "MAIN.md", "main\n");
    commit_all(&sb.main, "main moves");
    assert_eq!(first(&land(&sb, &a))["result"], land::LANDED);
    edit(&sb, "alice", &a, "src/two.py", "TWO = 2\n"); // a new transaction, based on the pre-rebase commit
    let res = land(&sb, &a);
    let why = first(&res)["reason"].as_str().map(str::to_string);
    assert_ne!(why.as_deref().map(|r| r.contains("created from")), Some(true), "{}", why.unwrap_or_default());
}
