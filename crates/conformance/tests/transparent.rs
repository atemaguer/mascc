//! Conformance: transparent mascc. `mascc setup` once, then agents start as usual: setup
//! without flags finds the harnesses; a second session in a checkout enters shared mode or is steered to a workspace of
//! its own; workspaces made by the harness (or by plain git) need nothing more; and the end of a session lands its
//! committed work (automation.landing on-done, the default).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mascc_conformance::sandbox_env::{mascc_hooks, re, read_json, sb_git, write_local_policy};
use mascc_conformance::scenario::{commit_all, is_ancestor};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const APP: &str = "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n";
const FILES: &[(&str, &str)] = &[("src/app.py", APP), ("README.md", "# demo\n")];
const CODEX_HOOK: &str = r"^MASCC_HOOK=1 .+ hook --agent codex$";

fn rx(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("regex {s}: {e}"))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(rx(pattern).is_match(text), "/{pattern}/ in:\n{text}");
}

fn assert_no_match(text: &str, pattern: &str) {
    assert!(!rx(pattern).is_match(text), "not /{pattern}/ in:\n{text}");
}

/// A fake HOME with the given harness config directories, and a PATH with the given fake programs.
fn machine(sb: &Sandbox, name: &str, dirs: &[&str], programs: &[&str]) -> Vec<(String, String)> {
    let home = sb.base.join(format!("machine-{name}"));
    for d in dirs {
        fs::create_dir_all(home.join(d)).unwrap();
    }
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for p in programs {
        let f = bin.join(p);
        fs::write(&f, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.s(), sb.process_env(&[])["PATH"]);
    vec![("HOME".into(), home.s().to_string()), ("PATH".into(), path)]
}

fn pairs(env: &[(String, String)]) -> Vec<(&str, &str)> {
    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// The same session, sending its boundary events with the landing run in the hook (MASCC_DAEMON=sync).
fn synced<'a>(a: &ClaudeAgent<'a>) -> ClaudeAgent<'a> {
    let mut env = a.env.clone();
    env.push((env::DAEMON.to_string(), "sync".to_string()));
    ClaudeAgent {
        sb: a.sb,
        session: a.session.clone(),
        cwd: a.cwd.clone(),
        prompt: a.prompt.clone(),
        transcript: a.transcript.clone(),
        agent_id: a.agent_id.clone(),
        env,
    }
}

/// An Edit of a file given by absolute path, whatever the agent's cwd.
fn edit_at(agent: &ClaudeAgent, file: &Path, from: &str, to: &str) -> CallResult {
    agent.call("Edit", json!({"file_path": file.s(), "old_string": from, "new_string": to, "replace_all": false}), || {
        let before = fs::read_to_string(file).unwrap();
        fs::write(file, before.replacen(from, to, 1)).unwrap();
        json!({"filePath": file.s(), "oldString": from, "newString": to, "originalFile": before, "structuredPatch": [],
               "userModified": false, "replaceAll": false})
    })
}

fn auto_events(sb: &Sandbox) -> Vec<Value> {
    sb.sql("SELECT detail_json FROM txn_event WHERE kind = 'auto'", &[])
        .iter()
        .map(|e| serde_json::from_str(e["detail_json"].as_str().unwrap()).unwrap())
        .collect()
}

fn main_head(sb: &Sandbox) -> String {
    git(&sb.main, &["rev-parse", "main"])
}

// ---------------------------------------------------------------- mascc setup without flags

// TS: 'both harnesses installed: hooks for both in every workspace, workspace hooks, git hooks, a default policy; idempotent'
#[test]
fn setup_both_harnesses_installed_hooks_for_both_git_hooks_a_default_policy_idempotent() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).no_setup());
    let env = machine(&sb, "both", &[".claude", ".codex"], &[]);
    let env = pairs(&env);
    let out = sb.mascc_with(cmd::SETUP, &sb.main, None, &env);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, "^mascc is enabled for ");
    assert_match(&out.stdout, r"Found Claude Code and Codex\.");
    assert_match(
        &out.stdout,
        r"Claude Code: hooks installed in 3 workspaces \(\.claude/settings\.local\.json\), with the workspace hooks\.",
    );
    assert_match(&out.stdout, r"Codex: hooks installed in 3 workspaces \(\.codex/hooks\.json\)\. Codex runs new hooks only after you trust them");
    assert_match(&out.stdout, r"Git hooks: installed \(post-merge, post-rewrite, post-commit, post-checkout\)\.");
    assert_match(&out.stdout, r"Policy: wrote \.mascc/policy\.json with the default settings");
    assert_match(&out.stdout, r"Landing: on-done \(the default\): ");
    assert_match(&out.stdout, r"Done\. Start your agents as usual\.\n$");
    assert_match(&out.stdout, r"Integration branch: main \(the repository's default branch, recorded now\): ");
    assert!(out.stdout.split('\n').count() <= 13, "a short summary (with the integration branch, the landing mode, the policy summary and the local exclude):\n{}", out.stdout);
    let mut roots = vec![sb.main.clone()];
    roots.extend(sb.workspaces().into_values());
    for root in &roots {
        let (events, _) = mascc_hooks(&read_json(root.join(".claude").join("settings.local.json")));
        for e in ["WorktreeCreate", "WorktreeRemove"] {
            assert!(events.iter().any(|x| x == e), "{}: {e}", root.display());
        }
        let (_, codex) = mascc_hooks(&read_json(root.join(".codex").join("hooks.json")));
        assert_eq!(codex.len(), 1);
        assert_match(&codex[0], CODEX_HOOK);
    }
    for h in ["post-merge", "post-rewrite", "post-commit", "post-checkout"] {
        assert!(sb.main.join(".git").join("hooks").join(h).exists(), "{h}");
    }
    let pol = sb.mascc_with(&argv![cmd::POLICY, "show"], &sb.main, None, &env);
    assert_match(&pol.stdout, r"source:\s+.*\.mascc/policy\.json");
    assert_match(&pol.stdout, r"landing mode:\s+on-done");

    // An older Codex hook (no --agent codex) is repaired; everything else is up to date.
    let codex_a = sb.wt("a").join(".codex").join("hooks.json");
    fs::write(&codex_a, fs::read_to_string(&codex_a).unwrap().replace(" --agent codex", "")).unwrap();
    let again = sb.mascc_with(cmd::SETUP, &sb.main, None, &env);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_match(&again.stdout, "Claude Code: hooks already up to date in 3 workspaces");
    assert!(rx("Codex: hooks installed in 3 workspaces").is_match(&again.stdout), "the repaired file counts as installed");
    assert_match(&again.stdout, "Git hooks: already up to date");
    assert_match(&again.stdout, r"Policy: \.mascc/policy\.json is already there\.");
    let (_, repaired) = mascc_hooks(&read_json(&codex_a));
    assert_eq!(repaired.len(), 1);
    assert_match(&repaired[0], CODEX_HOOK);
    let third = sb.mascc_with(cmd::SETUP, &sb.main, None, &env);
    assert_match(&third.stdout, "Codex: hooks already up to date");
}

// TS: 'only Codex installed (on the PATH): Codex hooks only; neither: Claude Code'
#[test]
fn setup_only_codex_installed_codex_hooks_only_neither_claude_code() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).no_setup().workspaces(&["a"]));
    let env = machine(&sb, "codex", &[], &["codex"]);
    let out = sb.mascc_with(&argv![cmd::SETUP, "--no-policy"], &sb.main, None, &pairs(&env));
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"Found Codex\.");
    assert_no_match(&out.stdout, "Claude Code:");
    assert!(sb.wt("a").join(".codex").join("hooks.json").exists());
    assert!(!sb.wt("a").join(".claude").exists());
    assert!(!sb.main.join(".mascc").exists(), "--no-policy");

    let none = machine(&sb, "none", &[], &[]);
    let r2 = sb.mascc_with(&argv![cmd::SETUP, "--no-policy"], &sb.main, None, &pairs(&none));
    assert_match(&r2.stdout, "Found neither Claude Code nor Codex; installing the Claude Code hooks");
    assert!(sb.wt("a").join(".claude").join("settings.local.json").exists());
}

// ---------------------------------------------------------------- workspaces made by the harness need no setup

// TS: 'WorktreeCreate: recorded with base and integration branch, and has the hooks'
#[test]
fn workspaces_workspace_create_recorded_with_base_and_integration_branch_and_has_the_hooks() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).no_setup().workspaces(&[]));
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "claude-code"], &sb.main).code, 0);
    // The WorktreeCreate answer is the new workspace's path, as plain text (not hook JSON): run the hook by hand.
    let payload = json!({"hook_event_name": "WorktreeCreate", "session_id": "s", "cwd": sb.main.s(), "name": "helper"});
    let res = sb.mascc_with(cmd::HOOK, &sb.main, Some(&to_json(&payload)), &[(env::HOOK_MARKER, "1")]);
    assert_eq!(res.code, 0, "{}", res.stderr);
    let dir = res.stdout.trim().split('\n').next_back().unwrap().to_string();
    let ws = sb.sql("SELECT branch, base_commit, target, origin FROM workspace WHERE locator = ?", &[json!(dir)]);
    assert_eq!(ws, vec![json!({"branch": "mascc/helper", "base_commit": main_head(&sb), "target": "main", "origin": "claude-code"})]);
    let (events, _) = mascc_hooks(&read_json(Path::new(&dir).join(".claude").join("settings.local.json")));
    assert!(events.iter().any(|e| e == "PreToolUse"), "hooks copied");
    // A session there is observed right away: no `mascc setup` or `mascc worktree new` in it.
    ClaudeAgent::new(&sb, "sub", &dir).edit("src/app.py", "RATE = 3", "RATE = 5");
    assert_eq!(sb.sql("SELECT * FROM txn_workspace WHERE locator = ?", &[json!(dir)]).len(), 1);
}

// TS: 'a workspace created with plain git (the Codex app, Claude Code without the hook) is adopted by the post-checkout hook'
#[test]
fn workspaces_a_workspace_created_with_plain_git_is_adopted_by_the_post_checkout_hook() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).no_setup().workspaces(&[]));
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--no-policy"], &sb.main).code, 0);
    let dir = sb.base.join("codex-wt");
    sb_git(&sb, &sb.main, &["worktree", "add", "-q", "--detach", dir.s()]);
    let real = dir.canonicalize().unwrap();
    let ws = sb.sql("SELECT branch, base_commit, target, origin FROM workspace WHERE locator = ?", &[json!(real.s())]);
    assert_eq!(ws, vec![json!({"branch": null, "base_commit": main_head(&sb), "target": "main", "origin": "adopted"})]);
    assert!(
        real.join(".codex").join("hooks.json").exists() && real.join(".claude").join("settings.local.json").exists(),
        "hooks copied"
    );
    assert_eq!(git(&real, &["status", "--porcelain"]), "", "hook files stay out of git status");
}

// TS: 'a session that starts in a workspace mascc does not know records it'
#[test]
fn workspaces_a_session_that_starts_in_a_workspace_mascc_does_not_know_records_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["x"]));
    if kinds::skip_if_clone(&sb, "x", "about a git worktree that git made, which mascc adopts; mascc makes or registers every clone, so a clone is never unknown") {
        return;
    }
    assert_eq!(sb.sql("SELECT * FROM workspace", &[]).len(), 0);
    ClaudeAgent::new(&sb, "s", sb.wt("x")).start();
    let ws = sb.sql("SELECT branch, target, origin FROM workspace", &[]);
    assert_eq!(ws, vec![json!({"branch": "x", "target": "main", "origin": "adopted"})]);
}

// ---------------------------------------------------------------- a second session in the same checkout

// TS: 'shared mode: the new agent is told in one sentence, the other one too, and warnings about the same file flow'
#[test]
fn second_session_shared_mode_both_are_told_and_warnings_about_the_same_file_flow() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    let alice = ClaudeAgent::new(&sb, "alice", &sb.main);
    let bob = ClaudeAgent::new(&sb, "bob", &sb.main);
    assert_eq!(alice.start().context, "", "alone: nothing to say");
    alice.read("src/app.py");
    let note = bob.start().context;
    assert_match(
        &note,
        r"^\[mascc\] Another agent \(agent alice\b.*\) is working in this same checkout \(.*\), on the same files: re-read a file before you change it",
    );
    // TS: note.split(/(?<=\.) /) — a space after a period ends a sentence.
    assert_eq!(note.split(". ").count(), 1, "one sentence: {note}");
    // Told once: a resumed or compacted session isn't told again.
    assert_eq!(bob.event("SessionStart", json!({"source": "compact"})).context, "");

    // The first agent hears about the second on its next tool call.
    assert_match(&alice.read("README.md").pre.context, r"Another agent \(agent bob\) started working in this same checkout");

    // Both change the same file: each is warned, high, that their edits can overwrite each other.
    alice.edit("src/app.py", "RATE = 3", "RATE = 4");
    let b = bob.edit("src/app.py", "return a * RATE", "return a * RATE + 1");
    assert_match(
        &b.post.as_ref().unwrap().context,
        r"\[high\] src/app\.py: agent alice is also changing this file in this same checkout .* your edits can overwrite each other",
    );
    assert_match(&alice.read("README.md").pre.context, r"\[high\] src/app\.py: agent bob just changed .* in this same checkout");
    // Nothing to land: the work is on the integration branch.
    synced(&bob).end();
    assert_eq!(sb.sql("SELECT * FROM txn_event WHERE kind IN ('auto', 'ready')", &[]).len(), 0);
    let st = sb.json(cmd::STATUS, &sb.main);
    let working: Vec<Value> = st["working"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| json!([w["shared"], w["sessions"].as_array().unwrap().len()]))
        .collect();
    assert_eq!(working, vec![json!([false, 1])], "bob ended: alice alone");
}

// TS: 'a session that ended earlier leaves no shared mode and no warnings'
#[test]
fn second_session_a_session_that_ended_earlier_leaves_no_shared_mode_and_no_warnings() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    let alice = ClaudeAgent::new(&sb, "alice", &sb.main);
    alice.edit("src/app.py", "RATE = 3", "RATE = 4");
    alice.stop();
    alice.end();
    let bob = ClaudeAgent::new(&sb, "bob", &sb.main);
    assert_eq!(bob.start().context, "");
    let b = bob.edit("src/app.py", "RATE = 4", "RATE = 5");
    assert_eq!(b.post.as_ref().unwrap().context, "");
    assert_eq!(b.pre.context, "");
}

// A worker whose shell went into another work's checkout to look at its diff was taken
// to work there, and that work was told "another agent started working in this same checkout". A session that started
// in another checkout and only looks is not one; once it writes there, it is.
#[test]
fn second_session_a_session_from_another_checkout_that_only_looks_is_not_one() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    assert_eq!(alice.start().context, "");
    assert_eq!(bob.start().context, "");
    alice.edit("src/app.py", "RATE = 3", "RATE = 4");
    bob.read("README.md");
    // bob's shell goes to alice's checkout (`cd ../a && git diff main`): Claude Code's cwd is there now.
    let visiting = ClaudeAgent::new(&sb, "bob", sb.wt("a"));
    visiting.event("CwdChanged", json!({ "old_cwd": sb.wt("b").s(), "new_cwd": sb.wt("a").s() }));
    let looked = visiting.bash("git diff main", || git(sb.wt("a"), &["diff", "main"]));
    assert_no_match(&looked.context, "same checkout");
    let a = alice.read("README.md");
    assert_no_match(&a.context, "same checkout");
    // Once bob writes in alice's checkout, he works there.
    visiting.edit("README.md", "# demo", "# demo!");
    assert_match(&alice.read("README.md").context, r"Another agent \(agent bob\b.*\) is working in this same checkout");
}

// TS: 'a lease applies between two sessions of one checkout (default_action deny)'
#[test]
fn second_session_a_lease_applies_between_two_sessions_of_one_checkout() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    write_local_policy(&sb, &json!({"default_action": "deny"}));
    let alice = ClaudeAgent::new(&sb, "alice", &sb.main);
    let bob = ClaudeAgent::new(&sb, "bob", &sb.main);
    alice.start();
    bob.start();
    alice.edit("src/app.py", "RATE = 3", "RATE = 4");
    let b = bob.edit("src/app.py", "RATE = 4", "RATE = 5");
    assert!(b.denied);
    assert_eq!(b.pre.decision(), Some("deny"));
    assert_match(b.pre.reason().unwrap(), r"src/app\.py is leased by agent alice");
}

// TS: 'steer: mascc makes a workspace for the new session and gives it the path; its work is recorded there'
#[test]
fn second_session_steer_mascc_makes_a_workspace_for_the_new_session_its_work_is_recorded_there() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    write_local_policy(&sb, &json!({"workspaces": {"shared": "steer"}}));
    let alice = ClaudeAgent::new(&sb, "alice", &sb.main);
    let bob = ClaudeAgent::new(&sb, "bob", &sb.main);
    alice.start();
    alice.read("src/app.py");
    let note = bob.start().context;
    let m = rx(r"made a workspace for you: (\S+) \(branch (\S+)\)\.").captures(&note).unwrap_or_else(|| panic!("{note}"));
    let (dir, branch) = (m[1].to_string(), m[2].to_string());
    assert_match(&note, &format!("give Read, Edit and Write absolute paths under {}", re(&dir)));
    assert!(Path::new(&dir).join("src/app.py").exists());
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
    assert_eq!(
        sb.sql("SELECT origin, owner AS session_id FROM workspace WHERE locator = ?", &[json!(dir)]),
        vec![json!({"origin": "steered", "session_id": "bob"})]
    );
    // Its cwd is still the main checkout (a hook can't move it), but its edits by absolute path are its workspace's.
    edit_at(&bob, &Path::new(&dir).join("src/app.py"), "RATE = 3", "RATE = 9");
    assert_eq!(
        sb.sql("SELECT DISTINCT t.locator AS workspace_root FROM call c JOIN txn_workspace t ON t.id = c.txn_id WHERE c.session_id = 'bob'", &[]),
        vec![json!({"workspace_root": dir})]
    );
    assert_eq!(sb.sql("SELECT w.locator AS workspace_root FROM session s JOIN workspace w ON w.id = s.workspace_id WHERE s.id = 'bob'", &[])[0]["workspace_root"], json!(dir));
    // After compaction it is reminded of its workspace.
    assert_match(&bob.event("SessionStart", json!({"source": "compact"})).context, "Reminder: your workspace is ");
    // It commits there; when it ends, its work lands (on-done) and the main checkout was never touched by it.
    commit_all(&dir, "rate 9");
    synced(&bob).end();
    assert_match(&git(&sb.main, &["show", "main:src/app.py"]), "RATE = 9");
}

// ---------------------------------------------------------------- on-done landing (the default)

// TS: 'committed work lands when the session ends; the agent and status say so'
#[test]
fn on_done_committed_work_lands_when_the_session_ends_the_agent_and_status_say_so() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.start();
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(&a, "rate 4");
    // The agent's turn ends with everything committed: it lands, and the agent hears so on its next tool call.
    synced(&s).stop();
    assert!(is_ancestor(&sb.main, "a", "main"), "landed");
    let ev = auto_events(&sb);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["result"], "landed");
    assert_eq!(ev[0]["done"], true);
    assert_match(&s.read("README.md").pre.context, r"mascc landed your commits on a into main \([0-9a-f]{7}\)");
    // More work, and the session ends: that lands too.
    s.edit("README.md", "# demo", "# demo 2");
    commit_all(&a, "readme");
    synced(&s).end();
    assert_match(&git(&sb.main, &["show", "main:README.md"]), "# demo 2");
    let st = sb.mascc(cmd::STATUS, &sb.main);
    assert_match(&st.stdout, r"Landed in the last day\n.*a → main\s+[0-9a-f]{7}\s+by mascc, automatically");
}

// TS: 'a subagent that finishes in its own workspace lands its committed work (SubagentStop)'
#[test]
fn on_done_a_subagent_that_finishes_in_its_own_workspace_lands_its_committed_work() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let a = sb.wt("a");
    ClaudeAgent::new(&sb, "s", &a).edit("src/app.py", "RATE = 3", "RATE = 6");
    ClaudeAgent::new(&sb, "s", &a).agent_id("sub1").read("README.md");
    commit_all(&a, "rate 6");
    // The parent session works elsewhere (the main checkout); the subagent's stop comes with the parent's cwd.
    let parent = ClaudeAgent::new(&sb, "s", &sb.main);
    parent.start();
    synced(&parent).event("SubagentStop", json!({"agent_id": "sub1", "agent_type": "general-purpose"}));
    assert!(is_ancestor(&sb.main, "a", "main"), "landed");
}

// TS: 'uncommitted work is never landed; nor while another session still works in the workspace'
#[test]
fn on_done_uncommitted_work_is_never_landed_nor_while_another_session_still_works_there() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let a = sb.wt("a");
    let main0 = main_head(&sb);
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(&a, "rate 4");
    s.edit("README.md", "# demo", "# demo 2"); // left uncommitted
    synced(&s).stop();
    synced(&s).end();
    assert_eq!(main_head(&sb), main0, "not landed: uncommitted changes");
    assert_eq!(auto_events(&sb).len(), 0);
    let st = sb.json(cmd::STATUS, &sb.main);
    let states: Vec<Value> = st["waiting"].as_array().unwrap().iter().map(|w| w["state"].clone()).collect();
    assert_eq!(states, vec![json!("uncommitted")]);

    git(&a, &["checkout", "--", "README.md"]);
    let t = ClaudeAgent::new(&sb, "t", &a);
    t.edit("src/app.py", "RATE = 4", "RATE = 5"); // another session, still working
    git(&a, &["checkout", "--", "src/app.py"]);
    let u = ClaudeAgent::new(&sb, "u", &a);
    u.start();
    synced(&u).end();
    assert_eq!(main_head(&sb), main0, "not landed: session t still works there");
    synced(&t).end();
    assert!(is_ancestor(&sb.main, "a", "main"), "the last session ended: landed");
}

// TS: 'a rejected landing is not landed: the next session in the workspace is told, and status shows the findings'
#[test]
fn on_done_a_rejected_landing_is_not_landed_the_next_session_is_told_and_status_shows_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({"landing": {"checks": ["false"]}}));
    let a = sb.wt("a");
    let main0 = main_head(&sb);
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(&a, "rate 4");
    synced(&s).end();
    assert_eq!(main_head(&sb), main0, "rejected: not landed");
    let next = ClaudeAgent::new(&sb, "s2", &a).start();
    assert_match(
        &next.context,
        r"When the last session in this workspace ended, mascc tried to land its committed work \(branch a\) into main, and the landing check rejected it: check failed",
    );
    let st = sb.mascc(cmd::STATUS, &sb.main);
    assert_match(&st.stdout, r"Waiting to land\n\s+wt-a a → main\s+1 commit\s+the automatic landing was rejected: check failed");
}

// TS: 'a landing that needs a merge conflict resolved is never done automatically'
#[test]
fn on_done_a_landing_that_needs_a_merge_conflict_resolved_is_never_done_automatically() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({"landing": {"validate": false}})); // no validation: the merge itself meets the conflict
    let a = sb.wt("a");
    sb.write_file(&sb.main, "src/app.py", &APP.replacen("RATE = 3", "RATE = 7", 1));
    commit_all(&sb.main, "main: rate 7");
    let main1 = main_head(&sb);
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(&a, "rate 4");
    synced(&s).end();
    assert_eq!(main_head(&sb), main1, "not landed");
    let ev = auto_events(&sb);
    assert_eq!(ev[0]["result"], "rejected");
    assert_match(
        ev[0]["reason"].as_str().unwrap(),
        r"merge conflict with main in src/app\.py needs resolving, and mascc never resolves one on its own",
    );
}

// TS: 'autonomous boundaries: the turn end commits the work, and it lands in the same Stop'
#[test]
fn on_done_autonomous_boundaries_the_turn_end_commits_the_work_and_it_lands_in_the_same_stop() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({"automation": {"boundaries": "autonomous"}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("src/app.py", "RATE = 3", "RATE = 8");
    synced(&s).stop();
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
    assert_match(&git(&sb.main, &["show", "main:src/app.py"]), "RATE = 8");
}

// TS: 'manual keeps landing to `mascc land`'
#[test]
fn on_done_manual_keeps_landing_to_mascc_land() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({"automation": {"landing": "manual"}}));
    let a = sb.wt("a");
    let main0 = main_head(&sb);
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(&a, "rate 4");
    synced(&s).end();
    assert_eq!(main_head(&sb), main0);
}

// ---------------------------------------------------------------- a second session in the same checkout, with a clock
// that goes backwards
//
// The clock going backwards between two events (MASCC_NOW per event, spec/gaps.md U20): whether a session stopped after
// it was last seen follows the order of the events (store revisions), not their times (was test/revisions.test.ts).

/// Date.UTC(2026, 10, 2, 9, 0, 0)
const T0: i64 = 1_793_610_000_000;

fn clock_backwards(seen: i64, stop: i64) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    let peer = ClaudeAgent::new(&sb, "peer", &sb.main);
    let at = |t: i64| sb.set_env(env::NOW, (T0 + t).to_string());
    at(seen);
    peer.read("README.md");
    at(stop);
    peer.stop();
    at(6_000);
    let me = ClaudeAgent::new(&sb, "me", &sb.main);
    assert_eq!(me.start().context, "", "the peer stopped after it was last seen: no shared mode");
    me.end();
    // Seen again after its Stop (a new tool call), though its clock reads earlier than both: working.
    at(seen.min(stop) - 500);
    peer.read("README.md");
    at(6_000);
    assert_match(
        &ClaudeAgent::new(&sb, "me2", &sb.main).start().context,
        r"Another agent \(agent peer\b.*\) is working in this same checkout",
    );
}

// TS: 'a session seen at +5s that stopped at +5s is not working there; seen again at an earlier time, it is'
#[test]
fn clock_backwards_seen_at_5s_stopped_at_5s() {
    clock_backwards(5_000, 5_000);
}

// TS: 'a session seen at +5s that stopped at +1s is not working there; seen again at an earlier time, it is'
#[test]
fn clock_backwards_seen_at_5s_stopped_at_1s() {
    clock_backwards(5_000, 1_000);
}

// TS: 'a session seen at +1s that stopped at +5s is not working there; seen again at an earlier time, it is'
#[test]
fn clock_backwards_seen_at_1s_stopped_at_5s() {
    clock_backwards(1_000, 5_000);
}
