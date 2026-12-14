//! Conformance: who lands (`automation.lander`). With `agent` (the default) the agent is told once per
//! state that its work is ready to land; with `harness` no notice tells it to run `mascc land` or to commit, and
//! "ready to land" is an event for the harness (`ready_to_land`, streamed by Watch).

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::{commit_all, land, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"), ("README.md", "# demo\n")];
/// The background runner runs inside the hook process, before the hook answers.
const SYNC: (&str, &str) = (env::DAEMON, "sync");

fn events(sb: &Sandbox, kind: &str) -> Vec<Value> {
    sb.sql("SELECT detail_json AS d FROM txn_event WHERE kind = ? ORDER BY id", &[json!(kind)])
        .iter()
        .map(|e| serde_json::from_str(e["d"].as_str().unwrap()).unwrap())
        .collect()
}

fn notes(sb: &Sandbox, kind: &str) -> Vec<String> {
    sb.sql("SELECT message FROM notification WHERE kind = ? ORDER BY id", &[json!(kind)]).iter().map(|n| n["message"].as_str().unwrap_or("").to_string()).collect()
}

fn commit(agent: &ClaudeAgent, wt: &std::path::Path, message: &str) -> String {
    let c = agent.bash(&format!("git commit -am {message:?}"), || {
        commit_all(wt, message);
        String::new()
    });
    c.post.map(|p| p.context).unwrap_or_default()
}

#[test]
fn lander_agent_ready_to_land_is_said_once_per_state_not_after_every_commit() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual" } }));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit(&s, &a, "rate 4");
    s.edit("README.md", "# demo", "# demo, two");
    commit(&s, &a, "readme");
    assert_eq!(events(&sb, "ready").len(), 2, "each commit is probed");
    let ready = notes(&sb, "landing");
    assert_eq!(ready.len(), 1, "said once while it stays ready: {ready:?}");
    assert!(ready[0].starts_with("Ready to land into main") && ready[0].contains("run `mascc land`"), "{}", ready[0]);
    assert!(events(&sb, "ready_to_land").is_empty(), "the agent lands: no harness event");
}

#[test]
fn lander_harness_no_notice_tells_the_agent_to_land_or_commit_and_the_harness_gets_an_event() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual", "lander": "harness" } }));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    // A passing test run after writes is a checkpoint: the agent is not asked to commit.
    let t = s.bash("npm test", String::new).post.map(|p| p.context).unwrap_or_default();
    assert!(!t.contains("commit"), "{t}");
    assert!(notes(&sb, "checkpoint").is_empty());
    commit(&s, &a, "rate 4");
    s.edit("README.md", "# demo", "# demo, two");
    commit(&s, &a, "readme");
    let next = s.read("README.md").pre.context;
    assert!(!next.contains("mascc land") && !next.contains("Ready to land"), "{next}");
    assert!(notes(&sb, "landing").iter().all(|m| !m.contains("mascc land")), "{:?}", notes(&sb, "landing"));
    let ev = events(&sb, "ready_to_land");
    assert_eq!(ev.len(), 1, "once per state: {ev:?}");
    assert_eq!((ev[0]["target"].as_str(), ev[0]["branch"].as_str()), (Some("main"), Some("a")));
    // The policy shows it.
    let p = sb.json(&argv![cmd::POLICY, "show"], &a);
    assert_eq!(p["automation"]["lander"], "harness", "{p}");
}

// ---- automation.landing: on-turn (a harness that merges at the end of every turn)

#[test]
fn on_turn_lands_at_the_end_of_an_agents_turn_not_at_a_subagents_and_defers_as_on_done() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "automation": { "landing": "on-turn" } }));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    let main0 = git(&sb.main, &["rev-parse", "main"]);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit(&s, &a, "rate 4");
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0, "a commit mid-turn lands nothing");
    s.event("SubagentStop", json!({ "agent_id": "sub1", "agent_type": "Explore" }));
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0, "a subagent's end is not the turn's end");
    // Uncommitted changes at the end of the turn: it waits (as on-done).
    s.edit("README.md", "# demo", "# demo, two");
    s.stop();
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0, "uncommitted changes: nothing lands");
    commit(&s, &a, "readme");
    s.stop();
    assert!(git(&sb.main, &["show", "main:src/app.py"]).contains("RATE = 4"), "the turn's end lands the work");
    assert!(git(&sb.main, &["show", "main:README.md"]).contains("two"));

    // Another party still working in the workspace: it waits for it (as on-done).
    s.edit("src/app.py", "RATE = 4", "RATE = 5");
    commit(&s, &a, "rate 5");
    let other = ClaudeAgent::new(&sb, "other", &a).env(SYNC.0, SYNC.1);
    other.read("README.md");
    let before = git(&sb.main, &["rev-parse", "main"]);
    s.stop();
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), before, "another session works in the workspace");
}

#[test]
fn manual_lands_nothing_at_the_end_of_a_turn() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual", "lander": "harness" } }));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    let main0 = git(&sb.main, &["rev-parse", "main"]);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit(&s, &a, "rate 4");
    s.stop();
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0);
    let st = sb.mascc(&argv![cmd::STATUS], &a);
    assert!(st.stdout.contains("the harness lands it") || !st.stdout.contains("run `mascc land`"), "{}", st.stdout);
}

// ---- automation.owners: the landing per owner (the owner's work lands on-turn, others' by a button)

#[test]
fn automation_owners_the_owners_work_lands_at_its_turn_end_another_owners_waits_for_the_harness() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "profile": "isolation", "automation": { "landing": "manual", "owners": { "alice u1": { "landing": "on-turn" } } } }));
    let shown = sb.json(&argv![cmd::POLICY, "show", "--json"], &sb.main);
    assert_eq!(shown["automation"]["owners"]["alice u1"]["landing"], "on-turn", "{shown}");
    assert_eq!(shown["automation"]["landing"], "manual");
    let text = sb.mascc(&argv![cmd::POLICY, "show"], &sb.main).stdout;
    assert!(text.contains("owner alice u1: landing on-turn"), "{text}");
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    let alice = ClaudeAgent::new(&sb, "alice-chat", &a).env(SYNC.0, SYNC.1).env("MASCC_OWNER", "alice u1");
    let bob = ClaudeAgent::new(&sb, "bob-chat", &b).env(SYNC.0, SYNC.1).env("MASCC_OWNER", "bob u2");
    let main0 = git(&sb.main, &["rev-parse", "main"]);
    bob.edit("README.md", "# demo", "# demo, by bob");
    commit(&bob, &b, "bob: readme");
    bob.stop();
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0, "bob's work waits: manual for every owner but alice");
    alice.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit(&alice, &a, "alice: rate 4");
    alice.stop();
    assert!(git(&sb.main, &["show", "main:src/app.py"]).contains("RATE = 4"), "alice's turn end lands her work");
    assert!(!git(&sb.main, &["show", "main:README.md"]).contains("bob"), "and not bob's");
    // A second chat of alice (same owner, same workspace) is the same owner's work.
    let alice2 = ClaudeAgent::new(&sb, "alice-chat-2", &a).env(SYNC.0, SYNC.1).env("MASCC_OWNER", "alice u1");
    alice2.edit("src/app.py", "RATE = 4", "RATE = 5");
    commit(&alice2, &a, "alice: rate 5");
    alice2.stop();
    assert!(git(&sb.main, &["show", "main:src/app.py"]).contains("RATE = 5"), "her other chat's turn end lands too");
    // bob's work is the harness's to land: status says so, and `mascc land` lands it.
    let st = sb.mascc(&argv![cmd::STATUS], &b).stdout;
    assert!(st.contains("the harness lands it"), "{st}");
    assert_eq!(land(&sb, &b, NO_ARGS).result, "landed");
    // An owner's entry is checked as `automation` is.
    write_local_policy(&sb, &json!({ "automation": { "owners": { "alice u1": { "landing": "sometimes" } } } }));
    let v = sb.mascc(&argv![cmd::POLICY, "validate"], &sb.main);
    assert_eq!(v.code, 1);
    assert!(format!("{}{}", v.stdout, v.stderr).contains("automation.owners.alice u1.landing"), "{v:?}");
}

// ---- automation.lander harness: no notice tells the agent to run a mascc command

#[test]
fn lander_harness_no_text_names_a_mascc_command_a_write_after_prepare_is_an_event_not_a_notice() {
    for lander in ["agent", "harness"] {
        let sb = Sandbox::with(RepoOptions::new().files(FILES));
        write_local_policy(&sb, &json!({ "automation": { "landing": "manual", "lander": lander } }));
        let (a, b) = (sb.wt("a"), sb.wt("b"));
        let alice = ClaudeAgent::new(&sb, "alice", &a);
        let bob = ClaudeAgent::new(&sb, "bob", &b);
        // A live warning about uncommitted work ends with the peek command.
        bob.read("src/app.py");
        alice.edit("src/app.py", "def foo(a):", "def foo(a, b):");
        let ctx = bob.read("README.md").context;
        assert!(ctx.contains("foo"), "{lander}: a warning: {ctx}");
        assert_eq!(ctx.contains("`mascc "), lander == "agent", "{lander}: {ctx}");
        // The harness prepares; a write afterwards puts the work back to active.
        commit(&alice, &a, "alice: foo b");
        let p = sb.mascc(&argv!["prepare", "--json"], &a);
        assert_eq!(p.code, 0, "{lander}: {p:?}");
        let said = alice.edit("README.md", "# demo", "# demo, again").context;
        if lander == "agent" {
            assert!(said.contains("Run `mascc prepare` again"), "{said}");
        } else {
            assert!(!said.contains("mascc prepare") && !said.contains("`mascc "), "nothing tells the agent to prepare: {said}");
        }
        assert_eq!(events(&sb, "unprepare").len(), 1, "{lander}: the harness's event (Watch: `unprepare`)");
    }
}

// ---- mascc status and a harness that passes the hooks itself

/// The `Hooks` line of `mascc status`.
fn hooks_line(sb: &Sandbox) -> String {
    let r = sb.mascc(&["status"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    r.stdout.lines().find(|l| l.starts_with("Hooks")).unwrap_or_else(|| panic!("no Hooks line: {}", r.stdout)).to_string()
}

#[test]
fn status_does_not_ask_for_setup_when_a_harness_passes_the_hooks_itself() {
    // No hooks installed (`setup --no-hooks`), no harness: mascc status asks for `mascc setup`.
    let sb = own_server_sandbox(RepoOptions::new().files(FILES));
    let line = hooks_line(&sb);
    assert!(line.contains("none installed: run `mascc setup`"), "{line}");
    assert_eq!(sb.json(&["status"], &sb.main)["hooks_by_harness"], Value::Null);

    // The policy says that a harness lands (and so passes the hooks): no `mascc setup`.
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual", "lander": "harness" } }));
    let line = hooks_line(&sb);
    assert!(line.contains("through the SDK (harness") && !line.contains("mascc setup"), "{line}");
    assert_eq!(sb.json(&["status"], &sb.main)["hooks_by_harness"], json!("lander"));
    let verbose = sb.mascc(&["status", "--verbose"], &sb.main).stdout;
    assert!(!verbose.contains("run `mascc setup`") && verbose.contains("through the SDK (harness"), "{verbose}");

    // Only an owner's settings name the harness: the same.
    write_local_policy(&sb, &json!({ "automation": { "owners": { "alice": { "lander": "harness" } } } }));
    assert!(hooks_line(&sb).contains("through the SDK (harness"));

    // A default policy, and work begun with a harness (the SDK's begin, through the server): no `mascc setup` either.
    let sb = own_server_sandbox(RepoOptions::new().files(FILES));
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let t = g.begin(&sb.wt("a"), "alice", "s-alice");
    g.observe(&t, read_of("README.md", None)).unwrap();
    drop(g);
    drop(s);
    let line = hooks_line(&sb);
    assert!(line.contains("through the SDK (harness; the work was begun with a harness)") && !line.contains("mascc setup"), "{line}");
    assert_eq!(sb.json(&["status"], &sb.main)["hooks_by_harness"], json!("begun"));
}

// ---- two landers of one work: mascc's own at the turn's end, and the harness's commit() (spec/sdk.md "Landing work
// twice"; an embedder's relay: automation.owners on-turn with lander harness, and commit() at the end of the turn)

/// The landing result of a `Commit` through `mascc serve` of the work in `wt`.
fn commit_through_serve(g: &GrpcConn, wt: &std::path::Path, session: &str) -> pb::LandResult {
    let txn = g.begin(wt, "alice", session);
    let req = pb::CommitRequest { txn: Some(txn), no_defer: true, max_attempts: Some(5), ..Default::default() };
    g.ok("Commit", |mut c| async move { c.commit(req).await }).result.expect("a landing result")
}

#[test]
fn two_landers_of_one_work_land_it_once_and_the_second_is_told_who_landed_it() {
    let sb = own_server_sandbox(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "profile": "isolation", "automation": { "landing": "manual", "lander": "harness", "owners": { "alice u1": { "landing": "on-turn" } } } }));
    let server = Server::start(&sb, &[]);
    let g = server.grpc();
    let a = sb.wt("a");
    // 1. The agent committed its work: the Stop event lands it (mascc's runner), then the harness's commit() comes.
    let alice = ClaudeAgent::new(&sb, "alice-chat", &a).env(SYNC.0, SYNC.1).env("MASCC_OWNER", "alice u1");
    alice.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit(&alice, &a, "alice: rate 4");
    alice.stop();
    let main1 = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
    assert!(git(&sb.main, &["show", "main:src/app.py"]).contains("RATE = 4"), "the turn's end landed it");
    let r = commit_through_serve(&g, &a, "relay-alice");
    assert_eq!(r.result, pb::LandOutcome::Landed as i32, "landed, not a rejection or no-transaction: {r:?}");
    let already = r.already_landed.as_ref().expect("alreadyLanded");
    assert!(already.by.contains("automatic landing") && already.by.contains("on-turn"), "{already:?}");
    assert_eq!(already.commit.as_deref(), Some(main1.as_str()));
    assert!(already.at.is_some());
    assert!(r.summary.contains("already in main"), "{}", r.summary);
    assert_eq!(git(&sb.main, &["rev-parse", "main"]).trim(), main1, "nothing landed again");

    // 2. mascc's landing is still running when the harness's commit() comes (it holds for 2 s before it lands): the
    // commit waits for it, and is told.
    write_local_policy(&sb, &json!({ "profile": "isolation", "automation": { "landing": "manual", "lander": "harness", "hold": "2s", "owners": { "alice u1": { "landing": "on-turn" } } } }));
    let alice = ClaudeAgent::new(&sb, "alice-chat-2", &a).env(env::DAEMON, "background").env("MASCC_OWNER", "alice u1");
    alice.edit("README.md", "# demo", "# demo, two");
    commit(&alice, &a, "alice: readme");
    alice.stop();
    // The runner the Stop event started has taken its lock (the relay's commit() came a second after the Stop).
    let auto = sb.store_path().parent().expect("the state directory").join("auto");
    let running = || std::fs::read_dir(&auto).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".lock"));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !running() {
        assert!(std::time::Instant::now() < until, "mascc's runner did not start");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let r = commit_through_serve(&g, &a, "relay-alice");
    assert_eq!(r.result, pb::LandOutcome::Landed as i32, "{r:?}");
    let already = r.already_landed.as_ref().unwrap_or_else(|| panic!("mascc's landing in progress was waited for: {r:?}"));
    assert!(already.by.contains("automatic landing"), "{already:?}");
    let main2 = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
    assert_ne!(main2, main1);
    assert_eq!(already.commit.as_deref(), Some(main2.as_str()));

    // 3. The harness lands, and sends its commit() again (its connection was lost before the answer): the second is
    // told that the first landed it.
    sb.write_file(&a, "src/app.py", "RATE = 5\n\n\ndef foo(a):\n    return a * RATE\n");
    git(&a, &["commit", "-qam", "relay: rate 5"]);
    let first = commit_through_serve(&g, &a, "relay-alice");
    assert_eq!((first.result, first.already_landed.is_none()), (pb::LandOutcome::Landed as i32, true), "{first:?}");
    let again = commit_through_serve(&g, &a, "relay-alice");
    assert_eq!(again.result, pb::LandOutcome::Landed as i32, "{again:?}");
    let already = again.already_landed.as_ref().expect("alreadyLanded");
    assert_eq!((already.by.as_str(), already.commit.as_deref()), ("commit()", first.candidate.as_deref()));
    // New commits after a landing are new work: they land, not "already".
    sb.write_file(&a, "README.md", "# demo, three\n");
    git(&a, &["commit", "-qam", "relay: readme three"]);
    let next = commit_through_serve(&g, &a, "relay-alice");
    assert_eq!((next.result, next.already_landed.is_none()), (pb::LandOutcome::Landed as i32, true), "{next:?}");
}
