//! Conformance: attached workspaces (spec/store.md §7.4, spec/hooks.md §7, spec/cli.md): a directory another program
//! manages (an orchestrator's own throwaway checkout, with a `.git` of its own and no remote), attached to a task of
//! the repository. mascc writes nothing in it; the hook records its events through `MASCC_REPO` and `MASCC_WORKSPACE`
//! whatever the payload's cwd; another attempt in a new directory continues the task's work; other agents are warned
//! about its uncommitted work; `prepare --task` validates the work from any directory of the repository (a temporary
//! detached worktree included) without its directory; the host records the landing (`land --record`) or the end
//! (`abort --task`); idle attached work is abandoned after `lease.abandon_attached_after`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n"), ("README.md", "# demo\n")];

/// The repository with one git worktree, wt-b (bob's).
fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["b"]))
}

/// A host's checkout of `commit` at `<sandbox>/host/<name>`: the repository's files at that commit, in a fresh git
/// repository of its own (no remote, one commit of the host's), as an orchestrator builds one per attempt.
fn host_checkout(sb: &Sandbox, name: &str, commit: &str) -> PathBuf {
    let dir = sb.base.join("host").join(name);
    fs::create_dir_all(&dir).unwrap();
    for f in git(&sb.main, &["ls-tree", "-r", "--name-only", commit]).lines() {
        let text = git(&sb.main, &["show", &format!("{commit}:{f}")]);
        sb.write_file(&dir, f, &format!("{text}\n"));
    }
    git(&dir, &["init", "-q", "-b", "work"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["-c", "user.name=host", "-c", "user.email=host@example.com", "commit", "-q", "-m", "attempt"]);
    dir
}

/// Every file under `dir` (its `.git` included) with its bytes' length and a digest: what would show any write.
fn listing(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let bytes = fs::read(&p).unwrap_or_default();
                let sum: u64 = bytes.iter().enumerate().fold(0u64, |h, (i, b)| h.wrapping_mul(31).wrapping_add(*b as u64 ^ i as u64));
                out.insert(p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), format!("{}:{sum}", bytes.len()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn attach(sb: &Sandbox, dir: &Path, base: &str, task: &str) -> Value {
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", base, "--task", task, "--agent", "tag-a", "--json"], &sb.base);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("attach --json ({e}): {}", r.stdout))
}

/// The task's agent in its attached directory, as the host runs it: the repository and the workspace in its env.
fn agent<'a>(sb: &'a Sandbox, session: &str, dir: &Path, id: &str, task: &str) -> ClaudeAgent<'a> {
    ClaudeAgent::new(sb, session, dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", id).env(env::AGENT, "tag-a").env(env::TASK, task)
}

fn txns(sb: &Sandbox, ws: &str) -> Vec<Value> {
    sb.sql("SELECT id, status, task_key, detail FROM (SELECT t.id, t.status, t.task_key, (SELECT detail_json FROM txn_event e WHERE e.txn_id = t.id AND e.kind IN ('commit', 'abort') ORDER BY e.id DESC LIMIT 1) AS detail FROM txn t WHERE t.workspace_id = ?) ORDER BY id", &[json!(ws)])
}

fn accesses(sb: &Sandbox, ws: &str) -> Vec<(String, String)> {
    sb.sql("SELECT r.path, a.mode FROM access a JOIN resource r ON r.id = a.resource_id WHERE a.workspace_id = ? ORDER BY a.id", &[json!(ws)])
        .into_iter()
        .map(|r| (r["path"].as_str().unwrap_or("").to_string(), r["mode"].as_str().unwrap_or("").to_string()))
        .collect()
}

fn attachment_dir(sb: &Sandbox, id: &str) -> PathBuf {
    sb.store_path().parent().unwrap().join("attached").join(id)
}

/// The commit the attached workspace `id` last published (its private git dir's `mascc-published`), if any.
fn published(sb: &Sandbox, id: &str) -> Option<String> {
    let text = fs::read_to_string(attachment_dir(sb, id).join("mascc-published")).ok()?;
    text.split('\t').next().map(str::to_string).filter(|c| c.len() == 40)
}

/// The kept packs of the repository (`objects/pack/*.keep`), by name.
fn kept_packs(sb: &Sandbox) -> Vec<String> {
    let dir = sb.main.join(".git/objects/pack");
    let mut out: Vec<String> = fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".keep")).collect()).unwrap_or_default();
    out.sort();
    out
}

#[test]
fn attach_records_the_hook_from_a_foreign_checkout_and_writes_nothing_there() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let before = listing(&dir);
    let a = attach(&sb, &dir, &base, "session-1");
    let id = a["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("ws-") && id.len() == 19, "{a:#}");
    assert_eq!((a["kind"].as_str(), a["base"].as_str(), a["task"].as_str(), a["txn"].clone()), (Some("attached"), Some(base.as_str()), Some("session-1"), Value::Null));
    assert_eq!(listing(&dir), before, "attach writes nothing in the directory");
    // Without --json: the id alone. Attaching the same directory again is the same workspace.
    let again = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", "session-1"], &sb.base);
    assert_eq!((again.code, again.stdout.trim()), (0, id.as_str()), "{}", again.stderr);
    let row = &sb.sql("SELECT kind, locator, origin, task_key, base_commit FROM workspace WHERE id = ?", &[json!(id)])[0];
    assert_eq!((row["kind"].as_str(), row["origin"].as_str(), row["task_key"].as_str()), (Some("attached"), Some("attached"), Some("session-1")));
    assert_eq!(row["locator"].as_str().map(PathBuf::from), Some(dir.canonicalize().unwrap()));

    // The agent works in the host's checkout: its cwd is a repository of its own, which knows nothing of mascc.
    let tag = agent(&sb, "s1", &dir, &id, "session-1");
    tag.start();
    tag.read("src/app.py");
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    // An SDK callback's payload has fields a harness's doesn't: they are ignored.
    let r = sb.hook_as(
        &json!({"session_id": "s1", "transcript_path": "/dev/null", "cwd": dir.s(), "hook_event_name": "UserPromptSubmit", "prompt": "go on",
                "sdk": {"mcp_server": {"type": "sdk", "name": "host"}}, "permission_suggestions": []}),
        AgentKind::ClaudeCode,
        &[("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", &id)],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let t = txns(&sb, &id);
    assert_eq!(t.len(), 1, "{t:?}");
    assert_eq!((t[0]["status"].as_str(), t[0]["task_key"].as_str()), (Some("open"), Some("session-1")));
    let acc = accesses(&sb, &id);
    assert!(acc.contains(&("src/app.py".into(), "read".into())) && acc.contains(&("src/app.py".into(), "write".into())), "paths relative to the attached directory: {acc:?}");
    // The host's repository is untouched: only the file the agent edited changed.
    let after = listing(&dir);
    let changed: Vec<&String> = after.keys().chain(before.keys()).filter(|k| after.get(*k) != before.get(*k)).collect();
    assert_eq!(changed.iter().map(|s| s.as_str()).collect::<std::collections::BTreeSet<_>>(), ["src/app.py"].into_iter().collect(), "{changed:?}");
    // mascc sees the directory's change against the base: the work's status, and its published state.
    let s = sb.json(&["check", "--json", "--all"], &sb.main);
    let mine = s["transactions"].as_array().unwrap().iter().find(|x| x["txn"]["id"] == t[0]["id"]).cloned().unwrap_or(Value::Null);
    assert!(mine.to_string().contains("src/app.py"), "{s:#}");
    assert!(published(&sb, &id).is_some(), "published, in the attachment's private git dir");
    assert!(!git(&sb.main, &["for-each-ref"]).contains("refs/mascc"), "no ref of mascc's in the repository");
    // An event without MASCC_REPO, in that foreign repository: mascc has nothing to do there.
    let n = sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"].as_i64();
    ClaudeAgent::new(&sb, "s-other", &dir).read("README.md");
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"].as_i64(), n);
    // Refused: a directory of the repository itself, a base the repository lacks, no task.
    for (d, b, t) in [(sb.wt("b"), base.as_str(), "x"), (dir.clone(), "0123456789012345678901234567890123456789", "x"), (dir.clone(), base.as_str(), "")] {
        let r = sb.mascc(&["workspace", "attach", d.s(), "--repo", sb.main.s(), "--base", b, "--task", t], &sb.base);
        assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    }
    // mascc land does not land it: its host does.
    let land = sb.mascc(&["land", "--txn", &t[0]["id"].to_string()], &sb.main);
    assert_eq!(land.code, 2, "{}{}", land.stdout, land.stderr);
    assert!(land.stderr.contains("attached workspace") && land.stderr.contains("land --record"), "{}", land.stderr);
}

#[test]
fn another_attempt_continues_the_work_and_other_agents_are_warned_about_it() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir1 = host_checkout(&sb, "attempt-1", &base);
    let r = sb.mascc(&["workspace", "attach", dir1.s(), "--repo", sb.main.s(), "--base", &base, "--task", "tag-7c1e/work/5b0f", "--agent", "tag-a", "--title", "Move billing", "--for", "Alice"], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let id = r.stdout.trim().to_string();
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.start();
    bob.read("src/app.py");
    let tag = agent(&sb, "s1", &dir1, &id, "tag-7c1e/work/5b0f");
    tag.start();
    tag.read("src/app.py");
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    // Bob read what the attached work changed: told at his next call, naming the work by its agent and labels, never
    // by its directory or workspace id.
    let told = bob.read("README.md").context;
    assert!(told.contains("tag-a (for Alice; \"Move billing\")") && told.contains("src/app.py"), "bob is warned about the attached work: {told}");
    assert!(!told.contains("attempt-1") && !told.contains(&id), "{told}");
    // And the other way: bob changes what the attached work read.
    bob.edit("src/app.py", "def bar():", "def bar2():");
    let told = tag.read("README.md").context;
    assert!(told.contains("bob") && told.contains("src/app.py"), "the attached agent is warned: {told}");
    let txn = txns(&sb, &id)[0]["id"].as_i64().unwrap();

    // The next attempt: a new directory, from a new base (the host merged main in), the earlier directory gone.
    sb.write_file(&sb.main, "README.md", "# moved\n");
    git(&sb.main, &["commit", "-q", "-am", "main moves"]);
    let base2 = git(&sb.main, &["rev-parse", "main"]);
    let dir2 = host_checkout(&sb, "attempt-2", &base2);
    sb.write_file(&dir2, "src/app.py", &fs::read_to_string(dir1.join("src/app.py")).unwrap());
    fs::remove_dir_all(&dir1).unwrap();
    let a2 = attach(&sb, &dir2, &base2, "tag-7c1e/work/5b0f");
    assert_eq!(a2["id"].as_str(), Some(id.as_str()), "the same workspace: {a2:#}");
    assert_eq!(a2["txn"].as_i64(), Some(txn), "its open work continues: {a2:#}");
    assert_eq!(a2["previous"]["dir"].as_str().map(PathBuf::from), Some(sb.base.join("host/attempt-1").canonicalize().unwrap_or(sb.base.join("host/attempt-1"))));
    let ev = sb.sql("SELECT kind, detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('attach', 'refresh') ORDER BY id", &[json!(txn)]);
    assert_eq!(ev.iter().map(|e| e["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["attach", "refresh"], "{ev:?}");
    assert_eq!((a2["title"].as_str(), a2["for"].as_str()), (Some("Move billing"), Some("Alice")), "the labels stay: {a2:#}");
    let tag2 = agent(&sb, "s2", &dir2, &id, "tag-7c1e/work/5b0f");
    tag2.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    let t = txns(&sb, &id);
    assert_eq!((t.len(), t[0]["id"].as_i64()), (1, Some(txn)), "one work across attempts: {t:?}");
    let loc = sb.sql("SELECT locator FROM workspace WHERE id = ?", &[json!(id)])[0]["locator"].as_str().map(PathBuf::from);
    assert_eq!(loc, Some(dir2.canonicalize().unwrap()));
}

/// A temporary detached worktree of main, as a host's landing check runs in; removed by the caller.
fn check_dir(sb: &Sandbox, name: &str) -> PathBuf {
    let d = sb.base.join(name);
    git(&sb.main, &["worktree", "add", "-q", "--detach", d.s(), "main"]);
    d
}

#[test]
fn prepare_task_validates_without_the_directory_and_the_host_records_the_landing() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let id = attach(&sb, &dir, &base, "session-1")["id"].as_str().unwrap().to_string();
    let tag = agent(&sb, "s1", &dir, &id, "session-1");
    tag.read("src/app.py");
    tag.edit("src/app.py", "return a * 2", "return a * 3");

    // Nothing blocks: exit 0, from an unregistered temporary worktree, the attached directory gone.
    fs::remove_dir_all(&dir).unwrap();
    let check = check_dir(&sb, "check-1");
    let ok = sb.mascc(&["prepare", "--task", "session-1", "--target", "main"], &check);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    assert!(ok.stdout.contains("ready to land"), "{}", ok.stdout);
    git(&sb.main, &["worktree", "remove", "--force", check.s()]);

    // Someone lands a change of the same lines: blocked, exit 1, a short text naming the file.
    sb.write_file(&sb.main, "src/app.py", &FILES[0].1.replace("return a * 2", "return a * 4"));
    git(&sb.main, &["commit", "-q", "-am", "bob's change"]);
    let check = check_dir(&sb, "check-2");
    let no = sb.mascc(&["prepare", "--task", "session-1", "--target", "main"], &check);
    assert_eq!(no.code, 1, "{}{}", no.stdout, no.stderr);
    assert!(no.stdout.starts_with("- [high] ww: src/app.py"), "{}", no.stdout);
    assert!(no.stdout.lines().last().unwrap().contains("is not ready to land in main: 1 blocking finding against main@"), "findings first, the verdict last: {}", no.stdout);
    assert!(no.stdout.len() < 16 * 1024 && !no.stdout.contains('\u{1b}'), "compact plain text: {}", no.stdout);
    let j = sb.json_codes(&["prepare", "--task", "session-1", "--target", "main", "--json"], &check, &[1]);
    assert!(!j["blocking"].as_array().unwrap().is_empty(), "{j:#}");
    // A task with no work: nothing blocks. Usage: exit 2.
    assert_eq!(sb.mascc(&["prepare", "--task", "nobody", "--target", "main"], &check).code, 0);
    assert_eq!(sb.mascc(&["prepare", "--task", "session-1", "--txn", "1"], &check).code, 2);
    git(&sb.main, &["worktree", "remove", "--force", check.s()]);

    // The host merges the work (its own merge commit) and records the landing.
    let merged = {
        git(&sb.main, &["checkout", "-q", "-b", "host-merge", &base]);
        sb.write_file(&sb.main, "src/app.py", &FILES[0].1.replace("return a * 2", "return a * 3"));
        git(&sb.main, &["commit", "-q", "-am", "the session's work"]);
        git(&sb.main, &["checkout", "-q", "main"]);
        git(&sb.main, &["merge", "-q", "-X", "theirs", "--no-edit", "host-merge"]);
        git(&sb.main, &["rev-parse", "HEAD"])
    };
    let rec = sb.json(&["land", "--record", &merged, "--task", "session-1", "--json"], &sb.main);
    assert_eq!((rec["result"].as_str(), rec["commit"].as_str(), rec["target"].as_str()), (Some("landed"), Some(merged.as_str()), Some("main")), "{rec:#}");
    let t = txns(&sb, &id);
    assert_eq!(t[0]["status"].as_str(), Some("committed"), "{t:?}");
    let cr = &sb.sql("SELECT result, candidate, target FROM commit_rec WHERE txn_id = ?", &[t[0]["id"].clone()])[0];
    assert_eq!((cr["result"].as_str(), cr["candidate"].as_str(), cr["target"].as_str()), (Some("landed"), Some(merged.as_str()), Some("main")));
    assert!(!attachment_dir(&sb, &id).exists(), "the attachment is closed");
    assert!(kept_packs(&sb).is_empty(), "its published state is gone");
    // Its host's later events are not recorded; recording again is harmless (best effort: exit 0); a commit the
    // repository lacks is not.
    let calls = sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"].as_i64();
    let dir2 = host_checkout(&sb, "late", &merged);
    agent(&sb, "s1", &dir2, &id, "session-1").read("README.md");
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"].as_i64(), calls);
    assert_eq!(sb.mascc(&["land", "--record", &merged, "--task", "session-1"], &sb.main).code, 0);
    assert_eq!(sb.mascc(&["land", "--record", "0123456789012345678901234567890123456789", "--task", "session-1"], &sb.main).code, 2);
    assert_eq!(sb.mascc(&["land", "--record", &merged], &sb.main).code, 2, "--record needs --task");
}

/// What the people who run mascc read about an attached work (spec/cli.md `status`, `prepare`): `mascc status` names it
/// by its agent and labels (never its directory, workspace id or branch), counts its changed files and says its host
/// lands it (its uncommitted files are its normal state); its hooks are passed by its host, so status does not advise
/// `mascc setup`; `check` names it so too; and a `prepare` that passes shows the findings that don't block.
#[test]
fn status_and_prepare_name_attached_work_by_its_labels_and_show_what_does_not_block() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let task = "tag-7c1e/glossary";
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--agent", "Builder", "--title", "Add a glossary", "--for", "Ada"], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let id = r.stdout.trim().to_string();
    let builder = ClaudeAgent::new(&sb, "s1", &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id).env(env::AGENT, "Builder").env(env::TASK, task);
    builder.start();
    builder.read("src/app.py");
    builder.edit("src/app.py", "return a * 2", "return a * 3");
    let name = "Builder (for Ada; \"Add a glossary\")";
    let hidden = |text: &str| {
        for secret in ["attempt-1", id.as_str(), "(detached)"] {
            assert!(!text.contains(secret), "names {secret}: {text}");
        }
    };

    let st = sb.mascc(&["status"], &sb.main);
    assert_eq!(st.code, 0, "{}", st.stderr);
    let out = &st.stdout;
    assert!(out.contains(&format!("  {name} → main  1 file changed; landed by its host")), "waiting to land: {out}");
    assert!(!out.contains("uncommitted changes") && !out.contains("0 commits"), "{out}");
    assert!(out.contains("for Ada; \"Add a glossary\"  Builder (Claude Code"), "working now: {out}");
    let hooks = out.lines().find(|l| l.starts_with("Hooks")).unwrap_or_default();
    assert!(hooks.contains("passed by the host for 1 attached workspace") && !hooks.contains("mascc setup"), "{hooks}");
    hidden(out);
    // --json may keep the directory; it says the work is attached and how it is named.
    let j = sb.json(&["status", "--json"], &sb.main);
    let w = j["waiting"].as_array().unwrap().iter().find(|w| w["attached"] == json!(true)).cloned().unwrap_or(Value::Null);
    assert_eq!((w["name"].as_str(), w["files"].as_i64(), w["state"].as_str(), w["task"].as_str()), (Some(name), Some(1), Some("host"), Some(task)), "{j:#}");
    // check names it so too.
    let ck = sb.mascc(&["check", "--all"], &sb.main);
    assert!(ck.stdout.contains(name), "{}{}", ck.stdout, ck.stderr);
    hidden(&ck.stdout);

    // A change of main to the same lines, with the policy making that a warning: prepare passes and shows it.
    write_local_policy(&sb, &json!({"rules": {"ww": "warn"}}));
    sb.write_file(&sb.main, "src/app.py", &FILES[0].1.replace("return a * 2", "return a * 4"));
    git(&sb.main, &["commit", "-q", "-am", "bob's change"]);
    let check = check_dir(&sb, "check-1");
    let ok = sb.mascc(&["prepare", "--task", task, "--target", "main"], &check);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    let lines: Vec<&str> = ok.stdout.lines().collect();
    assert!(lines[0].contains("is ready to land: validated against main@") && lines[0].ends_with("(1 finding, none blocking)"), "the verdict first: {}", ok.stdout);
    assert!(lines.get(1).is_some_and(|l| l.starts_with("- [high] ww: src/app.py")), "then the finding that does not block: {}", ok.stdout);
    git(&sb.main, &["worktree", "remove", "--force", check.s()]);
    // Plain prepare (by its txn) too: the verdict, then the finding.
    let txn = txns(&sb, &id)[0]["id"].as_i64().unwrap();
    let plain = sb.mascc(&["prepare", "--txn", &txn.to_string(), "--target", "main"], &sb.main);
    assert_eq!(plain.code, 0, "{}{}", plain.stdout, plain.stderr);
    assert!(plain.stdout.contains("(1 finding, none blocking)") && plain.stdout.contains("src/app.py"), "{}", plain.stdout);
    assert!(plain.stdout.lines().count() > 1, "{}", plain.stdout);

    // Landed by its host: the landed list names it and says so.
    let merged = git(&sb.main, &["rev-parse", "HEAD"]);
    assert_eq!(sb.mascc(&["land", "--record", &merged, "--task", task], &sb.main).code, 0);
    let st = sb.mascc(&["status"], &sb.main);
    assert!(st.stdout.lines().any(|l| l.contains(&format!("{name} → main")) && l.ends_with("by its host")), "{}", st.stdout);
    hidden(&st.stdout);
}

/// The hooks line once attached workspaces exist: the setup advice stays only for the repository's own workspaces that
/// agents work in without hooks.
#[test]
fn status_keeps_the_setup_advice_for_other_workspaces_without_hooks() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    attach(&sb, &dir, &base, "session-1");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob").read("README.md");
    let st = sb.mascc(&["status"], &sb.main);
    let hooks = st.stdout.lines().find(|l| l.starts_with("Hooks")).unwrap_or_default().to_string();
    assert!(hooks.contains("passed by the host for 1 attached workspace") && hooks.contains("none installed for 1 other workspace: run `mascc setup` there"), "{}", st.stdout);
}

#[test]
fn abort_task_ends_the_work_and_idle_attached_work_is_abandoned() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let now: i64 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;

    // abort --task: the work aborted, the attachment closed.
    let dir = host_checkout(&sb, "s2", &base);
    let id2 = attach(&sb, &dir, &base, "session-2")["id"].as_str().unwrap().to_string();
    agent(&sb, "s2", &dir, &id2, "session-2").edit("src/app.py", "return a * 2", "return a * 5");
    let r = sb.json(&["abort", "--task", "session-2", "--reason", "closed by its host", "--json"], &sb.main);
    assert_eq!((r["aborted"].as_bool(), r["detached"].as_bool()), (Some(true), Some(true)), "{r:#}");
    assert_eq!(txns(&sb, &id2)[0]["status"].as_str(), Some("aborted"));
    assert!(!attachment_dir(&sb, &id2).exists());
    assert!(fs::read_to_string(dir.join("src/app.py")).unwrap().contains("a * 5") && dir.join(".git").is_dir(), "its files are the host's: untouched");
    assert_eq!(sb.mascc(&["abort", "--task", "session-2"], &sb.main).code, 2, "nothing left to abort");

    // Expiry: nothing heard of an attached work for 24 hours (the default): abandoned by the next mascc command.
    let dir3 = host_checkout(&sb, "s3", &base);
    let id3 = attach(&sb, &dir3, &base, "session-3")["id"].as_str().unwrap().to_string();
    agent(&sb, "s3", &dir3, &id3, "session-3").env(env::NOW, &now.to_string()).edit("src/app.py", "return a * 2", "return a * 6");
    // Session 4 is attached 20 hours later, and nothing else is heard of it: its period starts at its attach.
    let dir4 = host_checkout(&sb, "s4", &base);
    let at = (now + 20 * 3_600_000).to_string();
    let r = sb.mascc_with(&["workspace", "attach", dir4.s(), "--repo", sb.main.s(), "--base", &base, "--task", "session-4"], &sb.base, None, &[(env::NOW, &at)]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let id4 = r.stdout.trim().to_string();
    let later = (now + 23 * 3_600_000).to_string();
    sb.mascc_with(&["workspace", "list"], &sb.main, None, &[(env::NOW, &later)]);
    assert_eq!(txns(&sb, &id3)[0]["status"].as_str(), Some("open"), "23 hours: still open");
    // Session 3's period is over; session 4's is not.
    let much_later = (now + 25 * 3_600_000).to_string();
    sb.mascc_with(&["workspace", "list"], &sb.main, None, &[(env::NOW, &much_later)]);
    let t = txns(&sb, &id3);
    assert_eq!(t[0]["status"].as_str(), Some("aborted"), "{t:?}");
    let detail: Value = serde_json::from_str(t[0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["reason"].as_str(), Some("idle"), "{detail:#}");
    assert!(!attachment_dir(&sb, &id3).exists());
    assert!(attachment_dir(&sb, &id4).exists(), "attached later: judged from its own attach");

    // lease.abandon_attached_after "off": never.
    let local = sb.store_path().parent().unwrap().join("policy.json");
    fs::write(&local, r#"{"version": 1, "lease": {"abandon_attached_after": "off"}}"#).unwrap();
    let dir5 = host_checkout(&sb, "s5", &base);
    let id5 = attach(&sb, &dir5, &base, "session-5")["id"].as_str().unwrap().to_string();
    agent(&sb, "s5", &dir5, &id5, "session-5").env(env::NOW, &now.to_string()).edit("src/app.py", "return a * 2", "return a * 7");
    let a_week = (now + 7 * 24 * 3_600_000).to_string();
    sb.mascc_with(&["workspace", "list"], &sb.main, None, &[(env::NOW, &a_week)]);
    assert_eq!(txns(&sb, &id5)[0]["status"].as_str(), Some("open"));
    assert!(attachment_dir(&sb, &id5).exists());
}

/// A `git` that says it is `version` and runs the real one for everything else, first on the sandbox's PATH.
fn fake_git(sb: &Sandbox, version: &str) {
    let real = safe_path().split(':').map(|d| Path::new(d).join("git")).find(|p| p.is_file()).expect("git on PATH");
    let dir = sb.home.join("old-git");
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join("git");
    fs::write(&p, format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'git version {version}'; exit 0; fi\nexec '{}' \"$@\"\n", real.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    sb.set_env("PATH", format!("{}:{}", dir.display(), safe_path()));
}

#[test]
fn a_host_s_contract_strict_mode_outside_reads_reattach_record_and_old_git() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let task = "tag-7c1e/conversation";
    let dir = host_checkout(&sb, "attempt-1", &base);
    let id = attach(&sb, &dir, &base, task)["id"].as_str().unwrap().to_string();

    // Strict mode: a repository or workspace the host names that isn't there is an error, never a fall back.
    let ev = |env: &[(&str, &str)]| {
        sb.hook_as(&json!({"session_id": "x", "transcript_path": "/dev/null", "cwd": dir.s(), "hook_event_name": "UserPromptSubmit", "prompt": "p"}), AgentKind::ClaudeCode, env)
    };
    let r = ev(&[("MASCC_STRICT", "1"), ("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", "ws-0000000000000000")]);
    assert!(r.code != 0 && r.stderr.contains("MASCC_WORKSPACE=ws-0000000000000000"), "{r:?}");
    let nowhere = sb.base.join("host");
    let r = ev(&[("MASCC_STRICT", "1"), ("MASCC_REPO", nowhere.s()), ("MASCC_WORKSPACE", &id)]);
    assert!(r.code != 0 && r.stderr.contains("MASCC_REPO="), "{r:?}");
    assert_eq!(ev(&[("MASCC_STRICT", "1"), ("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", &id)]).code, 0);
    // Without it, the unknown workspace records nothing (the cwd is no workspace of the repository).
    let r = ev(&[("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", "ws-0000000000000000")]);
    assert_eq!((r.code, r.stdout.as_str()), (0, ""), "{r:?}");

    // Reads outside the attached directory (the operator's checkout, a memory file) are not recorded.
    let tag = agent(&sb, "s1", &dir, &id, task).env("MASCC_STRICT", "1");
    let memory = sb.home.join("memory.md");
    fs::write(&memory, "notes\n").unwrap();
    for f in [sb.main.join("README.md"), memory] {
        let r = tag.call("Read", json!({"file_path": f.s()}), || json!({"type": "text", "file": {"filePath": f.s(), "content": "x", "numLines": 1, "startLine": 1, "totalLines": 1}}));
        assert_eq!(r.pre.code, 0);
    }
    tag.read("README.md");
    let acc = accesses(&sb, &id);
    assert_eq!(acc, vec![("README.md".to_string(), "read".to_string())], "only its own file: {acc:?}");
    let elsewhere = sb.sql("SELECT COUNT(*) AS n FROM access a JOIN call c ON c.id = a.call_id WHERE c.workspace_id = ? AND (a.workspace_id IS NULL OR a.workspace_id != ?)", &[json!(id), json!(id)]);
    assert_eq!(elsewhere[0]["n"].as_i64(), Some(0), "nothing recorded outside it");

    // A call killed between its Pre and Post, then the next attempt: the call is over.
    let (_, pending) = tag.pre("Edit", json!({"file_path": dir.join("src/app.py").s(), "old_string": "a * 2", "new_string": "a * 9", "replace_all": false}));
    assert_eq!(sb.sql("SELECT status FROM call WHERE call_key = ?", &[json!(pending.id)])[0]["status"].as_str(), Some("pending"));
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    let dir2 = host_checkout(&sb, "attempt-2", &base);
    sb.write_file(&dir2, "src/app.py", &fs::read_to_string(dir.join("src/app.py")).unwrap());
    attach(&sb, &dir2, &base, task);
    assert_eq!(sb.sql("SELECT status FROM call WHERE call_key = ?", &[json!(pending.id)])[0]["status"].as_str(), Some("abandoned"));

    // The host lands the work (cwd outside the repository: --repo); a record again, with nothing open, of the target's
    // tip: best effort, exit 0.
    let landed = {
        sb.write_file(&sb.main, "src/app.py", &FILES[0].1.replace("return a * 2", "return a * 3"));
        git(&sb.main, &["commit", "-q", "-am", "the task's work"]);
        git(&sb.main, &["rev-parse", "HEAD"])
    };
    let rec = sb.mascc(&["land", "--record", &landed, "--task", task, "--repo", sb.main.s()], &sb.base);
    assert_eq!(rec.code, 0, "{}{}", rec.stdout, rec.stderr);
    assert_eq!(sb.mascc(&["land", "--record", &landed, "--task", task], &sb.main).code, 0);
    let dir3 = host_checkout(&sb, "attempt-3", &landed);

    // A git older than mascc needs: attach refuses at once (exit 2, one line, and the reason as JSON).
    fake_git(&sb, "2.30.0");
    let r = sb.mascc(&["workspace", "attach", dir3.s(), "--repo", sb.main.s(), "--base", &base, "--task", "t-old", "--json"], &sb.base);
    assert_eq!(r.code, 2, "{r:?}");
    assert_eq!(r.stderr.lines().count(), 1, "{}", r.stderr);
    let e: Value = serde_json::from_str(&r.stdout).unwrap();
    assert!(e["error"].as_str().unwrap_or("").contains("2.38"), "{e:#}");
}

/// `workspace attach` with `args` besides the directory, the repository and the task (exit 0, its JSON).
fn attach_with(sb: &Sandbox, dir: &Path, task: &str, args: &[&str]) -> Value {
    let mut all = vec!["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--task", task, "--json"];
    all.extend_from_slice(args);
    let r = sb.mascc(&all, &sb.base);
    assert_eq!(r.code, 0, "attach {args:?}: {}{}", r.stdout, r.stderr);
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("attach --json ({e}): {}", r.stdout))
}

/// What the attached workspace `id` last published differs from `base` in.
fn own_changes(sb: &Sandbox, id: &str, base: &str) -> Vec<String> {
    let wip = published(sb, id).expect("published");
    git(&sb.main, &["diff", "--name-only", base, &wip]).lines().map(str::to_string).collect()
}

/// A commit in the repository on top of `parent` (no branch moves): `files` changed, the rest as in `parent`; with
/// `merge`, a merge of it as second parent (its other files win where `files` says nothing).
fn commit_on(sb: &Sandbox, parent: &str, merge: Option<&str>, files: &[(&str, &str)], msg: &str) -> String {
    let tmp = sb.base.join(format!("tmp-{msg}").replace(' ', "-"));
    git(&sb.main, &["-c", "core.hooksPath=/dev/null", "worktree", "add", "-q", "--detach", tmp.s(), parent]);
    if let Some(m) = merge {
        git(&tmp, &["-c", "core.hooksPath=/dev/null", "-c", "user.name=host", "-c", "user.email=host@example.com", "merge", "-q", "--no-edit", "--no-ff", m]);
    }
    for (f, text) in files {
        sb.write_file(&tmp, f, text);
    }
    git(&tmp, &["add", "-A"]);
    git(&tmp, &["-c", "core.hooksPath=/dev/null", "-c", "user.name=host", "-c", "user.email=host@example.com", "commit", "-q", "--allow-empty", "-m", msg]);
    let c = git(&tmp, &["rev-parse", "HEAD"]);
    git(&sb.main, &["-c", "core.hooksPath=/dev/null", "worktree", "remove", "--force", tmp.s()]);
    c
}

#[test]
fn start_gives_the_base_merge_base_with_the_target_and_labels_are_sticky() {
    let sb = sandbox();
    let t0 = git(&sb.main, &["rev-parse", "main"]);
    let task = "tag-7c1e/work/5b0f";
    let app3 = FILES[0].1.replace("return a * 2", "return a * 3");

    // The plain case: the directory starts from the target's tip.
    let d1 = host_checkout(&sb, "s-1", &t0);
    let a1 = attach_with(&sb, &d1, task, &["--start", &t0, "--target", "main", "--agent", "tag-a", "--title", "Move billing", "--for", "Alice"]);
    let id = a1["id"].as_str().unwrap().to_string();
    assert_eq!((a1["base"].as_str(), a1["base_from"].as_str()), (Some(t0.as_str()), Some("start")), "{a1:#}");
    agent(&sb, "s1", &d1, &id, task).edit("src/app.py", "return a * 2", "return a * 3");
    assert_eq!(own_changes(&sb, &id, &t0), vec!["src/app.py"]);

    // The target moves; the host merges it into the work (the merge is in the repository) and the next attempt starts
    // from that merge: the base is the target commit merged in, so the target's lines are not the work's own. Labels,
    // agent and target given before stay.
    sb.write_file(&sb.main, "README.md", "# demo\n\nmore\n");
    git(&sb.main, &["commit", "-q", "-am", "someone else's work"]);
    let t1 = git(&sb.main, &["rev-parse", "main"]);
    let w = commit_on(&sb, &t0, None, &[("src/app.py", &app3)], "the work");
    let m = commit_on(&sb, &w, Some(&t1), &[], "merge the target");
    let d2 = host_checkout(&sb, "s-2", &m);
    let a2 = attach_with(&sb, &d2, task, &["--start", &m, "--base", &t0]);
    assert_eq!(a2["id"].as_str(), Some(id.as_str()));
    assert_eq!((a2["base"].as_str(), a2["base_from"].as_str()), (Some(t1.as_str()), Some("start")), "{a2:#}");
    assert_eq!((a2["title"].as_str(), a2["for"].as_str(), a2["agent"].as_str(), a2["target"].as_str()), (Some("Move billing"), Some("Alice"), Some("tag-a"), Some("main")), "sticky: {a2:#}");
    agent(&sb, "s2", &d2, &id, task).edit("src/app.py", "return a * 3", "return a * 4");
    assert_eq!(own_changes(&sb, &id, &t1), vec!["src/app.py"], "not the target's README");

    // The host lands it; the target moves on; the session goes on in a directory from its own delivery (an ancestor
    // of the target's tip): the landed lines are not the new work's own, and nothing blocks.
    let landed = commit_on(&sb, &t1, None, &[("src/app.py", &FILES[0].1.replace("return a * 2", "return a * 4"))], "delivery");
    git(&sb.main, &["merge", "-q", "--ff-only", &landed]);
    let rec = sb.mascc(&["land", "--record", &landed, "--task", task], &sb.main);
    assert_eq!(rec.code, 0, "{}{}", rec.stdout, rec.stderr);
    sb.write_file(&sb.main, "other.txt", "x\n");
    git(&sb.main, &["add", "other.txt"]);
    git(&sb.main, &["commit", "-q", "-m", "more of someone else's work"]);
    let d3 = host_checkout(&sb, "s-3", &landed);
    let a3 = attach_with(&sb, &d3, task, &["--start", &landed, "--title", "Move billing, part 2"]);
    assert_eq!((a3["base"].as_str(), a3["base_from"].as_str()), (Some(landed.as_str()), Some("start")), "{a3:#}");
    assert_eq!((a3["title"].as_str(), a3["for"].as_str(), a3["target"].as_str()), (Some("Move billing, part 2"), Some("Alice"), Some("main")), "sticky after the landing: {a3:#}");
    let tag3 = agent(&sb, "s3", &d3, &id, task);
    tag3.read("src/app.py");
    let j = sb.json(&["prepare", "--task", task, "--target", "main", "--json"], &sb.main);
    assert_eq!((j["prepared"].as_bool(), j["findings"].as_array().map(Vec::len)), (Some(true), Some(0)), "{j:#}");
    tag3.edit("README.md", "more", "more and more");
    assert_eq!(own_changes(&sb, &id, &landed), vec!["README.md"], "not the landed app.py");

    // Fallbacks to --base: no such target branch, a start the repository lacks; neither: exit 2.
    let d4 = host_checkout(&sb, "s-4", &t0);
    let a4 = attach_with(&sb, &d4, "t-4", &["--start", &t0, "--target", "no-such-branch", "--base", &t0]);
    assert_eq!((a4["base"].as_str(), a4["base_from"].as_str()), (Some(t0.as_str()), Some("base")), "{a4:#}");
    let a5 = attach_with(&sb, &d4, "t-4", &["--start", "0123456789012345678901234567890123456789", "--target", "main", "--base", &t0]);
    assert_eq!(a5["base_from"].as_str(), Some("base"), "{a5:#}");
    let r = sb.mascc(&["workspace", "attach", d4.s(), "--repo", sb.main.s(), "--task", "t-5", "--start", "0123456789012345678901234567890123456789", "--target", "main", "--json"], &sb.base);
    assert_eq!(r.code, 2, "{r:?}");
    assert!(serde_json::from_str::<Value>(&r.stdout).unwrap()["error"].as_str().unwrap_or("").contains("--base"), "{}", r.stdout);
    let r = sb.mascc(&["workspace", "attach", d4.s(), "--repo", sb.main.s(), "--task", "t-5"], &sb.base);
    assert_eq!(r.code, 2, "{r:?}");
}

// ---------------------------------------------------------------- the work's delivery limits

/// A call that reads nothing of interest: it takes the next delivery (at its Pre, or at its Post).
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).context
}

#[test]
fn attach_sets_the_work_s_max_per_delivery_over_the_policy_for_that_work_only() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let a = attach_with(&sb, &dir, "follow-up", &["--base", &base, "--agent", "tag-a", "--max-per-delivery", "1"]);
    let id = a["id"].as_str().unwrap().to_string();
    assert_eq!((a["max_per_delivery"].as_i64(), a["interruptions_per_hour"].clone()), (Some(1), Value::Null), "{a:#}");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.start();
    let tag = agent(&sb, "s1", &dir, &id, "follow-up");
    tag.start();
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    tag.edit("README.md", "# demo", "# Demo");
    // Bob's work is not the attached work: the policy's limit (5), two warnings at once.
    bob.edit("src/app.py", "return a * 2", "return a * 4");
    let told = bob.edit("README.md", "# demo", "# DEMO").context;
    assert!(warning_items(&told).len() >= 2, "the policy for other work: {told}");
    // The attached work: one warning per delivery, the rest stays queued for the next one.
    let call = tag.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false}));
    let pre = call.pre.context;
    assert_eq!(warning_items(&pre).len(), 1, "one line for a short follow-up: {pre}");
    assert!(pre.contains("…and 1 more"), "{pre}");
    let post = call.post.map(|p| p.context).unwrap_or_default();
    assert_eq!(warning_items(&post).len(), 1, "the next one at the next delivery: {post}");
    assert_eq!(poke(&tag), "", "none left");

    // Sticky: an attach that doesn't give it keeps it; another value changes it; `policy` drops it.
    let a = attach_with(&sb, &dir, "follow-up", &["--base", &base]);
    assert_eq!(a["max_per_delivery"].as_i64(), Some(1), "kept: {a:#}");
    let a = attach_with(&sb, &dir, "follow-up", &["--base", &base, "--max-per-delivery", "policy", "--interruptions-per-hour", "0"]);
    assert_eq!((a["max_per_delivery"].clone(), a["interruptions_per_hour"].as_i64()), (Value::Null, Some(0)), "{a:#}");
    let r = sb.sql("SELECT value FROM meta WHERE key = ?", &[json!(format!("attached-labels:{id}"))]);
    let v: Value = serde_json::from_str(r[0]["value"].as_str().unwrap()).unwrap();
    assert_eq!((v["max_per_delivery"].clone(), v["interruptions_per_hour"].as_i64(), v["agent"].as_str()), (Value::Null, Some(0), Some("tag-a")), "stored on the work: {v}");

    // Refused, exit 2 with the reason: out of range, not a number.
    for (opt, val) in [("--max-per-delivery", "0"), ("--max-per-delivery", "21"), ("--max-per-delivery", "two"), ("--interruptions-per-hour", "many"), ("--interruptions-per-hour", "1.5")] {
        let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", "follow-up", opt, val, "--json"], &sb.base);
        assert_eq!(r.code, 2, "{opt} {val}: {}{}", r.stdout, r.stderr);
        assert!(r.stderr.contains(opt) && serde_json::from_str::<Value>(&r.stdout).unwrap()["error"].as_str().is_some_and(|e| e.contains(opt)), "{}{}", r.stdout, r.stderr);
    }
}

#[test]
fn attach_sets_the_work_s_interruption_ceiling_counted_across_its_sessions() {
    let sb = sandbox();
    sb.unset_env(env::TEST_TIERS);
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let a = attach_with(&sb, &dir, "long-task", &["--base", &base, "--agent", "tag-a", "--interruptions-per-hour", "1"]);
    let id = a["id"].as_str().unwrap().to_string();
    assert_eq!(a["interruptions_per_hour"].as_i64(), Some(1), "{a:#}");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.start();
    // The host starts a session per turn: the first turn is interrupted once.
    let turn1 = agent(&sb, "turn-1", &dir, &id, "long-task");
    turn1.start();
    turn1.edit("src/app.py", "return a * 2", "return a * 3");
    bob.edit("src/app.py", "return a * 2", "return a * 4");
    let first = poke(&turn1);
    assert_eq!(warning_items(&first).len(), 1, "the first interruption: {first}");
    // The next turn, a new session of the same work: the work's ceiling is reached, what would interrupt waits.
    let turn2 = agent(&sb, "turn-2", &dir, &id, "long-task");
    turn2.start();
    turn2.edit("README.md", "# demo", "# Demo");
    // Bob is not the attached work: the policy's ceiling (12 a session) lets his warnings interrupt him.
    let told = bob.edit("README.md", "# demo", "# DEMO").context;
    assert!(!warning_items(&told).is_empty() && !told.contains("held"), "{told}");
    let next = poke(&turn2);
    assert!(warning_items(&next).is_empty(), "held: {next}");
    assert!(
        regex::Regex::new(r"(?m)^- \d+ more warnings? held: this work's interruptions reached their ceiling \(1 an hour, set for this work at its attach\)\. They come at your next commit or passing test run\.").unwrap().is_match(&next),
        "{next}"
    );
    // `--interruptions-per-hour policy`: back to the policy's ceiling, per session.
    attach_with(&sb, &dir, "long-task", &["--base", &base, "--interruptions-per-hour", "policy"]);
    let told = poke(&turn2);
    assert!(!warning_items(&told).is_empty() && !told.contains("held"), "the policy's ceiling, per session: {told}");
}

#[test]
fn the_published_state_is_kept_out_of_the_repository_s_refs_and_from_its_gc() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let id = attach(&sb, &dir, &base, "session-1")["id"].as_str().unwrap().to_string();
    // An earlier mascc published to a ref of the repository: the next publish removes it.
    git(&sb.main, &["update-ref", &format!("refs/mascc/wip/{id}"), &base]);
    let tag = agent(&sb, "s1", &dir, &id, "session-1");
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    let wip = published(&sb, &id).expect("published at the call (no PostToolBatch from this session)");
    // Nothing of it in what git shows the operator: no ref, not in `git log --all`, nothing a `push --mirror` sends.
    assert_eq!(git(&sb.main, &["for-each-ref", "--format=%(refname)"]), "refs/heads/b\nrefs/heads/main", "only the repository's own refs");
    assert!(!git(&sb.main, &["log", "--all", "--format=%H"]).contains(&wip));
    // Its objects are in a kept pack of the repository: gc, even pruning everything unreachable now, leaves them.
    assert_eq!(kept_packs(&sb).len(), 1, "{:?}", kept_packs(&sb));
    fs::remove_dir_all(&dir).unwrap();
    git(&sb.main, &["gc", "-q", "--prune=now"]);
    git(&sb.main, &["repack", "-a", "-d", "-q"]);
    assert!(git(&sb.main, &["show", &format!("{wip}:src/app.py")]).contains("return a * 3"), "its objects survive the repository's gc");
    let check = check_dir(&sb, "check-1");
    let ok = sb.mascc(&["prepare", "--task", "session-1", "--target", "main"], &check);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    git(&sb.main, &["worktree", "remove", "--force", check.s()]);
    // Another attempt that publishes a new state: one kept pack still (the earlier one is removed).
    let dir2 = host_checkout(&sb, "attempt-2", &base);
    attach(&sb, &dir2, &base, "session-1");
    agent(&sb, "s2", &dir2, &id, "session-1").edit("src/app.py", "return a * 2", "return a * 4");
    let wip2 = published(&sb, &id).unwrap();
    assert_ne!(wip2, wip);
    assert_eq!(kept_packs(&sb).len(), 1, "{:?}", kept_packs(&sb));
    // The end of the work removes it all: the attachment, its kept pack.
    assert_eq!(sb.mascc(&["abort", "--task", "session-1"], &sb.main).code, 0);
    assert!(!attachment_dir(&sb, &id).exists() && kept_packs(&sb).is_empty());
    assert!(!git(&sb.main, &["for-each-ref"]).contains("refs/mascc"));
}

#[test]
fn attached_work_publishes_once_per_batch_and_not_for_reads() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let id = attach(&sb, &dir, &base, "session-1")["id"].as_str().unwrap().to_string();
    let tag = agent(&sb, "s1", &dir, &id, "session-1");
    let file = dir.join("src/app.py");
    let edit = |old: &str, new: &str| {
        let input = json!({"file_path": file.s(), "old_string": old, "new_string": new, "replace_all": false});
        let (_, c) = tag.pre("Edit", input);
        let before = fs::read_to_string(&file).unwrap();
        fs::write(&file, before.replacen(old, new, 1)).unwrap();
        c
    };
    let respond = || json!({"filePath": file.s()});
    tag.event("UserPromptSubmit", json!({"prompt": "go"}));
    // The session's first write, before mascc knows it sends PostToolBatch: published at the call.
    let c = edit("return a * 2", "return a * 3");
    tag.post(&c, respond());
    let first = published(&sb, &id).expect("published at the call");
    tag.batch(&[&c]);
    assert_eq!(published(&sb, &id).as_deref(), Some(first.as_str()));
    // Reads publish nothing (even when the directory changed meanwhile: the next write's batch, or the turn's end, does).
    let mtime = || fs::metadata(attachment_dir(&sb, &id).join("mascc-published")).unwrap().modified().unwrap();
    let at = mtime();
    sb.write_file(&dir, "notes.txt", "by the host\n");
    let (_, r) = tag.pre("Read", json!({"file_path": file.s()}));
    tag.post(&r, json!({"type": "text", "file": {"filePath": file.s(), "content": "", "numLines": 0, "startLine": 1, "totalLines": 0}}));
    tag.batch(&[&r]);
    assert_eq!((published(&sb, &id).as_deref(), mtime()), (Some(first.as_str()), at), "a batch of reads publishes nothing");
    fs::remove_file(dir.join("notes.txt")).unwrap();
    // Now it is known to: two writes in one batch are published once, at its PostToolBatch.
    let c1 = edit("return a * 3", "return a * 4");
    let c2 = edit("return foo(1) + foo(2)", "return foo(1) + foo(5)");
    tag.post(&c1, respond());
    tag.post(&c2, respond());
    assert_eq!(published(&sb, &id).as_deref(), Some(first.as_str()), "not at the calls");
    tag.batch(&[&c1, &c2]);
    let second = published(&sb, &id).unwrap();
    assert_ne!(second, first);
    assert!(git(&sb.main, &["show", &format!("{second}:src/app.py")]).contains("foo(5)"), "the batch's state");
    // A batch cut short (no PostToolBatch): published at the next event.
    let c3 = edit("return a * 4", "return a * 8");
    tag.post(&c3, respond());
    assert_eq!(published(&sb, &id).as_deref(), Some(second.as_str()));
    tag.event("UserPromptSubmit", json!({"prompt": "go on"}));
    let third = published(&sb, &id).unwrap();
    assert!(git(&sb.main, &["show", &format!("{third}:src/app.py")]).contains("a * 8"), "published at the next event");
}

#[test]
fn a_payload_cwd_may_spell_the_attached_directory_through_a_symlink() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let real = host_checkout(&sb, "attempt-1", &base).canonicalize().unwrap();
    // The host attaches one spelling (as macOS's /tmp/x for /private/tmp/x), and its payloads carry the other.
    let link = sb.base.join("link-to-attempt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    for (attach_as, cwd, task, session) in [(&link, &real, "via-link", "s1"), (&real, &link, "via-real", "s2")] {
        let id = attach(&sb, attach_as, &base, task)["id"].as_str().unwrap().to_string();
        let tag = agent(&sb, session, cwd, &id, task);
        tag.read("src/app.py");
        tag.edit("src/app.py", if task == "via-link" { "return a * 2" } else { "return a * 3" }, if task == "via-link" { "return a * 3" } else { "return a * 2" });
        let acc = accesses(&sb, &id);
        assert!(acc.contains(&("src/app.py".into(), "read".into())) && acc.contains(&("src/app.py".into(), "write".into())), "{task}: paths relative to the attached directory: {acc:?}");
        let loc = sb.sql("SELECT locator FROM workspace WHERE id = ?", &[json!(id)])[0]["locator"].as_str().map(PathBuf::from);
        assert_eq!(loc.as_deref(), Some(real.as_path()), "{task}: the directory, as a real path");
        assert!(published(&sb, &id).is_some(), "{task}: its state is published");
        assert_eq!(sb.mascc(&["abort", "--task", task], &sb.main).code, 0);
    }
}

/// The warnings `status --warnings --json` reads, delivered by asking (spec/cli.md `status`): exit 0, their paths.
fn held_paths(sb: &Sandbox, args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> Vec<String> {
    let mut all = vec!["status", "--warnings", "--json"];
    all.extend(args);
    let r = sb.mascc_with(&all, cwd, None, env);
    assert_eq!(r.code, 0, "status --warnings {args:?} in {}: {}{}", cwd.display(), r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.stdout));
    let mut paths: Vec<String> = v["warnings"].as_array().unwrap().iter().filter_map(|w| w["path"].as_str().map(str::to_string)).collect();
    paths.dedup();
    paths
}

/// Spec cli.md `status --warnings`: in an attached directory (a `.git` of its host's, no repository of mascc's) the
/// command finds the attached workspace as the hook does: by the directory alone, by `MASCC_REPO` and
/// `MASCC_WORKSPACE`, or by `--task` (with `--repo`, from a directory of no repository), and reads the warnings queued
/// for its work; asking delivers them. A directory in no workspace of `MASCC_REPO` is an error, not the main checkout's.
#[test]
fn status_warnings_reads_an_attached_work_s_queued_warnings() {
    let files: &[(&str, &str)] = &[("a.txt", "one\ntwo\n"), ("b.txt", "one\ntwo\n"), ("c.txt", "one\ntwo\n")];
    let sb = Sandbox::with(RepoOptions::new().files(files).workspaces(&["b"]));
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "attempt-1", &base);
    let id = attach(&sb, &dir, &base, "warned")["id"].as_str().unwrap().to_string();
    let tag = agent(&sb, "s1", &dir, &id, "warned");
    tag.start();
    for f in ["a.txt", "b.txt", "c.txt"] {
        tag.edit(f, "one\n", "ONE\n");
    }
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.start();

    // By the directory alone: no MASCC_REPO, no MASCC_WORKSPACE.
    bob.edit("a.txt", "one\n", "One\n");
    assert_eq!(held_paths(&sb, &[], &dir, &[]), ["a.txt"], "by the directory");
    assert_eq!(held_paths(&sb, &[], &dir, &[]), Vec::<String>::new(), "asking delivered them");
    // By MASCC_REPO and MASCC_WORKSPACE, as the host runs its agent (from any directory).
    bob.edit("b.txt", "one\n", "One\n");
    assert_eq!(held_paths(&sb, &[], &sb.base, &[("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", &id)]), ["b.txt"], "by MASCC_WORKSPACE");
    // By the task, with --repo, from a directory of no repository.
    bob.edit("c.txt", "one\n", "One\n");
    assert_eq!(held_paths(&sb, &["--task", "warned", "--repo", sb.main.s()], &sb.base, &[]), ["c.txt"], "by --task");

    // MASCC_REPO with a directory in none of its workspaces; a task with no work; --all.
    let r = sb.mascc_with(&["status", "--warnings"], &sb.base, None, &[("MASCC_REPO", sb.main.s())]);
    assert!(r.code == 1 && r.stderr.contains("is in no workspace of the repository"), "{}{}", r.stdout, r.stderr);
    let r = sb.mascc(&["status", "--warnings", "--task", "nope", "--repo", sb.main.s()], &sb.base);
    assert!(r.code == 1 && r.stderr.contains("task nope: no work recorded"), "{}{}", r.stdout, r.stderr);
    let r = sb.mascc(&["status", "--warnings", "--all"], &sb.main);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
}
