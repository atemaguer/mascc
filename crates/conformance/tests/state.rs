//! Conformance: work state (spec/cli.md `mascc state`, spec/grpc.md `State` and the `state` event):
//! where one work stands against its target, at both levels.
//!
//! - the inner level, each state: equal, behind, ahead (committed and uncommitted), both; fits clean, and not clean
//!   naming the units; a landing in progress, landed by mascc itself, rejected with its sentence;
//! - a landing gives every other open work a `state` event (now behind), resumable from the store;
//! - the outer level from refs and a summary alone: two clones of one remote, no shared store;
//! - privacy: with `signals.events: owners`, another user gets the state without what the work changes.

use std::path::Path;

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::{commit_all, land, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

/// `mascc state --json <args>` in `cwd`.
fn state(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[&str]) -> Value {
    let r = sb.mascc(&argv![&["state", "--json"], args], cwd);
    assert_eq!(r.code, 0, "mascc state {args:?}: {}{}", r.stderr, r.stdout);
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.stdout))
}

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Commit on main directly (as a person would, outside mascc).
fn commit_on_main(sb: &Sandbox, rel: &str, content: &str, message: &str) -> String {
    sb.write_file(&sb.main, rel, content);
    commit_all(&sb.main, message)
}

/// The events of `kind` in the store, in order (`mascc events --json --kinds <kind>`, run in `cwd`).
fn events_of(sb: &Sandbox, cwd: impl AsRef<Path>, kind: &str) -> Vec<Value> {
    let r = sb.mascc(&["events", "--json", "--kinds", kind], cwd);
    assert_eq!(r.code, 0, "{}", r.stderr);
    r.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// Wait (at most 30 s) until `f` gives Some.
fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(std::time::Instant::now() < end, "waited 30 s for {what}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The `state` events of the store, in order: (txn, state).
fn recorded(sb: &Sandbox) -> Vec<(i64, Value)> {
    sb.sql("SELECT txn_id AS t, detail_json AS d FROM txn_event WHERE kind = 'state' ORDER BY id", &[])
        .iter()
        .map(|r| (r["t"].as_i64().unwrap(), serde_json::from_str(r["d"].as_str().unwrap()).unwrap()))
        .collect()
}

#[test]
fn the_inner_level_equal_ahead_behind_both_and_whether_the_target_fits() {
    let sb = Sandbox::new();
    // mascc brings main into a workspace by itself after a tool call (automation.sync auto): off, to see it behind.
    write_local_policy(&sb, &json!({ "automation": { "sync": "off" } }));
    let a = sb.wt("a");
    let alice = ClaudeAgent::new(&sb, "s-alice", &a).env(env::AGENT, "alice");
    alice.read("src/app.py");

    // Equal: nothing either way; merging the target in is clean.
    let s = state(&sb, &a, &[]);
    assert_eq!(s["level"], "inner");
    assert_eq!((s["work"]["agent"].as_str(), s["work"]["branch"].as_str(), s["target"].as_str()), (Some("alice"), Some("a"), Some("main")), "{s:#}");
    assert_eq!((n(&s["behind"]["count"]), n(&s["ahead"]["count"])), (0, 0), "{s:#}");
    assert_eq!(s["ahead"]["uncommitted"]["files"], json!([]), "{s:#}");
    assert_eq!(s["fits"]["clean"], true, "{s:#}");
    assert_eq!(s["landing"]["status"], "none");
    assert_eq!(s["lander"], json!({ "by": "mascc", "when": "on-done", "else": "agent", "policy": "automation.landing" }));
    assert!(n(&s["asOf"]["revision"]) > 0, "{s:#}");
    assert_eq!(s["unknown"], json!([]), "the inner level knows every field: {s:#}");

    // Ahead: uncommitted, then committed.
    alice.edit("src/app.py", "    return a\n", "    return a + 1\n");
    let s = state(&sb, &a, &[]);
    assert_eq!(strs(&s["ahead"]["uncommitted"]["files"]), ["src/app.py"], "{s:#}");
    assert_eq!(n(&s["ahead"]["count"]), 0);
    alice.commit("foo adds one");
    let s = state(&sb, &a, &[]);
    assert_eq!((n(&s["ahead"]["count"]), strs(&s["ahead"]["files"])), (1, vec!["src/app.py".to_string()]), "{s:#}");
    assert_eq!(s["ahead"]["commits"][0]["subject"], "foo adds one");
    assert_eq!(s["ahead"]["uncommitted"]["files"], json!([]));

    // Behind as well (both): main moved, by someone outside mascc; a change elsewhere fits.
    let readme = commit_on_main(&sb, "README.md", "# demo, renamed\n", "readme");
    let s = state(&sb, &a, &[]);
    assert_eq!((n(&s["behind"]["count"]), n(&s["ahead"]["count"])), (1, 1), "{s:#}");
    assert_eq!(s["behind"]["commits"][0]["commit"], readme.as_str());
    assert_eq!(s["behind"]["commits"][0]["subject"], "readme");
    assert!(!strs(&s["behind"]["by"]).is_empty(), "by whom: {s:#}");
    assert_eq!(s["fits"]["clean"], true, "{s:#}");

    // A change of main to the same lines: it would not fit, and the state names the unit (file, lines, function).
    commit_on_main(&sb, "src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1)\n", "foo doubles");
    let s = state(&sb, &a, &[]);
    assert_eq!(n(&s["behind"]["count"]), 2);
    assert_eq!(s["fits"]["clean"], false, "{s:#}");
    let units = s["fits"]["units"].as_array().unwrap();
    assert_eq!(units.len(), 1, "{s:#}");
    assert_eq!(units[0]["path"], "src/app.py");
    assert_eq!(units[0]["lines"], json!([[2, 2]]), "{s:#}");
    assert_eq!(strs(&units[0]["symbols"]), ["foo"], "{s:#}");
    // Changing nothing: the workspace is where it was.
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
    assert_eq!(sb.read_file(&a, "README.md"), "# demo\n");

    // Uncommitted changes count too: a text file's heading changed on both sides.
    commit_on_main(&sb, "README.md", "# demo, renamed\n\n## Usage\n\nRun it.\n", "usage");
    alice.edit("README.md", "# demo", "# demo\n\n## Usage\n\nCall it.");
    let s = state(&sb, &a, &[]);
    let units = s["fits"]["units"].as_array().unwrap();
    let readme = units.iter().find(|u| u["path"] == "README.md").unwrap_or_else(|| panic!("{s:#}"));
    assert!(readme["names"].is_array() || readme["whole"] == true, "{readme}");

    // Equal again for b, which nothing touched but main moved: behind only.
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.read("README.md");
    let s = state(&sb, sb.wt("b"), &[]);
    assert_eq!((n(&s["behind"]["count"]), n(&s["ahead"]["count"])), (3, 0), "{s:#}");
    assert_eq!(s["fits"]["clean"], true, "a fast-forward fits: {s:#}");

    // --all: both works; --work by branch, by transaction.
    let all = state(&sb, &sb.main, &["--all"]);
    assert_eq!(all.as_array().unwrap().len(), 2, "{all:#}");
    let by_branch = state(&sb, &sb.main, &["--work", "b"]);
    assert_eq!(by_branch["work"]["agent"], "bob");
    let txn = by_branch["work"]["txn"].as_i64().unwrap().to_string();
    assert_eq!(state(&sb, &sb.main, &["--work", &txn])["work"]["agent"], "bob");
    let none = sb.mascc(&["state", "--work", "nobody"], &sb.main);
    assert_eq!(none.code, 1, "{}", none.stdout);
    assert!(none.stderr.contains("no work named 'nobody'"), "{}", none.stderr);
    // In the main checkout (the target checked out): which work to name.
    let here = sb.mascc(&["state"], &sb.main);
    assert_eq!(here.code, 1, "{}", here.stdout);
    assert!(
        here.stderr.contains("no work here: this checkout has the target main checked out. Run it in a work's workspace, or name one with --work <workspace, branch or task> (the open works: "),
        "{}",
        here.stderr
    );
    assert!(here.stderr.contains("wt-b (branch b)"), "{}", here.stderr);
    // A branch no work of the store is on (a worktree made with plain git, no hook ran in it): from refs, and its
    // worktree's uncommitted files.
    let c = sb.base.join("plain-c");
    git(&sb.main, &["worktree", "add", "-q", "-b", "c", c.s(), "main"]);
    sb.write_file(&c, "notes.md", "# notes\n");
    commit_all(&c, "notes");
    sb.write_file(&c, "todo.md", "- one\n");
    let s = state(&sb, &sb.main, &["--work", "c"]);
    assert_eq!((s["work"]["txn"].clone(), s["work"]["branch"].as_str()), (Value::Null, Some("c")), "{s:#}");
    assert_eq!((n(&s["ahead"]["count"]), strs(&s["ahead"]["uncommitted"]["files"])), (1, vec!["todo.md".to_string()]), "{s:#}");
    assert_eq!(s["unknown"], json!([]), "no work, so no landing attempt to be unknown; its worktree's files are read: {s:#}");
    // The text.
    let t = sb.mascc(&["state", "--work", "a"], &sb.main);
    assert_eq!(t.code, 0, "{}", t.stderr);
    assert!(t.stdout.contains("behind") && t.stdout.contains("not clean") && t.stdout.contains("src/app.py lines 2-2 (foo)"), "{}", t.stdout);
}

#[test]
fn the_landing_rejected_with_its_sentence_then_landed_and_every_other_work_hears_it() {
    let sb = Sandbox::new();
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual" }, "landing": { "checks": ["test ! -f STOP"] } }));
    let alice = ClaudeAgent::new(&sb, "s-alice", &a).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "s-bob", &b).env(env::AGENT, "bob");
    alice.edit("src/app.py", "    return a\n", "    return a + 1\n");
    alice.write("STOP", "x\n");
    alice.commit("foo adds one");
    bob.read("README.md");
    let s = state(&sb, &a, &[]);
    assert_eq!(s["lander"], json!({ "by": "agent", "when": "manual", "policy": "automation.lander" }));

    // Rejected: the sentence and the findings.
    let r = land(&sb, &a, NO_ARGS);
    assert_eq!(r.result, "rejected", "{:#}", r.raw);
    let s = state(&sb, &a, &[]);
    assert_eq!(s["landing"]["status"], "rejected", "{s:#}");
    assert!(s["landing"]["sentence"].as_str().is_some_and(|t| t.starts_with("The changes were not landed in main")), "{s:#}");
    assert!(s["landing"]["at"].is_i64());

    // Landed: the commit, when, by whom; bob is now behind by it, with its landing sentence and who landed it, and
    // heard it as a `state` event without asking.
    git(&a, &["rm", "-q", "STOP"]);
    alice.commit("no stop");
    let before = recorded(&sb).len();
    let r = land(&sb, &a, NO_ARGS);
    assert_eq!(r.result, "landed", "{:#}", r.raw);
    let s = state(&sb, &sb.main, &["--work", "a"]);
    assert_eq!(s["landing"]["status"], "landed", "{s:#}");
    assert_eq!(s["landing"]["by"], "mascc land");
    let tip = git(&sb.main, &["rev-parse", "main"]);
    assert_eq!(s["landing"]["commit"], tip.as_str(), "{s:#}");
    let s = state(&sb, &b, &[]);
    assert_eq!(n(&s["behind"]["count"]), 3, "alice's two commits and the landing's merge: {s:#}");
    let landing = &s["behind"]["commits"][0]["landing"];
    assert_eq!(landing["sentence"], "The changes landed in main.", "{s:#}");
    assert_eq!(landing["who"], "alice (".to_string() + s["work"]["owner"].as_str().unwrap() + ")", "{s:#}");
    assert_eq!(strs(&s["behind"]["by"])[0], landing["who"].as_str().unwrap());
    let after = recorded(&sb);
    let bob_txn = s["work"]["txn"].as_i64().unwrap();
    let heard: Vec<&Value> = after[before..].iter().filter(|(t, _)| *t == bob_txn).map(|(_, v)| v).collect();
    assert_eq!(heard.len(), 1, "bob's state was recorded once by the landing: {after:#?}");
    assert_eq!(n(&heard[0]["behind"]["count"]), 3);

    // The event stream: `state` events, asked for by kind; resumable from a revision.
    let r = sb.mascc(&["events", "--json", "--kinds", "state", "--txn", &bob_txn.to_string()], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let es: Vec<Value> = r.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = es.last().unwrap_or_else(|| panic!("no state event: {}", r.stdout));
    assert_eq!(last["kind"], "state");
    assert_eq!(last["work"]["agent"], "bob");
    assert_eq!(n(&last["state"]["behind"]["count"]), 3, "{last:#}");
    assert_eq!(last["state"]["asOf"]["revision"], last["revision"], "{last:#}");
    let since = (n(&last["revision"]) - 1).to_string();
    let again = sb.mascc(&["events", "--json", "--kinds", "state", "--since", &since], &sb.main);
    assert!(again.stdout.lines().any(|l| serde_json::from_str::<Value>(l).unwrap()["revision"] == last["revision"]), "{}", again.stdout);
    // Not asked for, not sent: a subscriber that names no kinds gets the stream it always got.
    let plain = sb.mascc(&["events", "--json"], &sb.main);
    assert!(!plain.stdout.lines().any(|l| serde_json::from_str::<Value>(l).unwrap()["kind"] == "state"), "{}", plain.stdout);
}

/// A branch no work is on, checked out in a workspace mascc made (`mascc worktree new`) where no hook ran: its
/// uncommitted changes count in `fits`. Until 2026-12-02 `fits` said clean here (nothing committed of its own, so
/// "trivially" clean) though the uncommitted change and main's change are to the same line, and nothing in `unknown`
/// said it had not looked. A branch no workspace has checked out: its uncommitted changes can't be read, and `unknown`
/// says `fits` doesn't know them. Asking by the workspace's id or name answers as asking by its branch (until
/// 2026-12-02: no work, refused).
#[test]
fn a_branch_with_no_work_counts_its_uncommitted_changes_in_fits() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &json!({ "automation": { "sync": "off" } }));
    let w = sb.base.join("wt-w");
    let r = sb.mascc(&["worktree", "new", "w", "--dir", w.s()], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let branch = git(&w, &["branch", "--show-current"]);
    // An uncommitted change to foo's body, then main changes the same line.
    sb.write_file(&w, "src/app.py", "def foo(a):\n    return a + 1\n\n\ndef bar():\n    return foo(1)\n");
    commit_on_main(&sb, "src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1)\n", "foo doubles");
    let s = state(&sb, &sb.main, &["--work", &branch]);
    assert_eq!((s["work"]["txn"].clone(), s["work"]["branch"].as_str()), (Value::Null, Some(branch.as_str())), "no work: {s:#}");
    assert_eq!((n(&s["behind"]["count"]), n(&s["ahead"]["count"])), (1, 0), "{s:#}");
    assert_eq!(strs(&s["ahead"]["uncommitted"]["files"]), ["src/app.py"], "{s:#}");
    assert_eq!(s["fits"]["clean"], false, "the uncommitted change meets main's: {s:#}");
    let units = s["fits"]["units"].as_array().unwrap();
    assert_eq!((units.len(), units[0]["path"].as_str()), (1, Some("src/app.py")), "{s:#}");
    assert_eq!(strs(&units[0]["symbols"]), ["foo"], "{s:#}");
    assert_eq!(s["unknown"], json!([]), "{s:#}");
    // Asked by its workspace's id or name (no work in it), the same answer, naming the workspace.
    let id = sb.sql("SELECT id FROM workspace WHERE name = 'w'", &[]).first().and_then(|r| r["id"].as_str().map(str::to_string)).expect("mascc recorded the workspace");
    for by in [id.as_str(), "w"] {
        let t = state(&sb, &sb.main, &["--work", by]);
        assert_eq!((t["work"]["workspace"].as_str(), t["work"]["workspaceName"].as_str(), t["work"]["branch"].as_str()), (Some(id.as_str()), Some("w"), Some(branch.as_str())), "by {by}: {t:#}");
        assert_eq!((t["fits"].clone(), t["ahead"].clone(), t["unknown"].clone()), (s["fits"].clone(), s["ahead"].clone(), s["unknown"].clone()), "by {by}: {t:#}");
    }
    // Changing nothing.
    assert!(git(&w, &["status", "--porcelain"]).ends_with(" src/app.py") && sb.read_file(&w, "src/app.py").contains("a + 1"));

    // An uncommitted change main did not touch: clean.
    git(&w, &["checkout", "--", "src/app.py"]);
    sb.write_file(&w, "notes.md", "# notes\n");
    let s = state(&sb, &sb.main, &["--work", &branch]);
    assert_eq!((s["fits"]["clean"].as_bool(), strs(&s["ahead"]["uncommitted"]["files"])), (Some(true), vec!["notes.md".to_string()]), "{s:#}");

    // A branch no workspace has checked out: `fits` is of its committed tip, and says it could not see the rest.
    git(&sb.main, &["branch", "d", "main~1"]);
    let s = state(&sb, &sb.main, &["--work", "d"]);
    assert_eq!(s["ahead"]["uncommitted"], Value::Null, "{s:#}");
    assert_eq!(s["fits"]["clean"], true, "{s:#}");
    assert_eq!(s["unknown"], json!(["uncommitted", "fits.uncommitted"]), "{s:#}");
}

/// When the target moves, every branch the store knows hears it, not only open works: a work that landed, and a
/// workspace with no work yet each get a `state` event; and a `target-moved` event says from where to where, how many
/// commits, who, and the landing's sentence when it was one. Also with no work open at all: a commit on main made
/// outside mascc, seen by `mascc serve`'s watcher, is a `target-moved` by its author (no sentence), and the same
/// branches hear it. Until 2026-12-02 only open works got a `state` event, and nothing said the target moved.
#[test]
fn when_the_target_moves_every_branch_the_store_knows_hears_it_and_target_moved_says_who() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &json!({ "automation": { "sync": "off" } }));
    // A workspace with no work yet.
    let w = sb.base.join("wt-w");
    let r = sb.mascc(&["worktree", "new", "w", "--dir", w.s()], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let wbranch = git(&w, &["branch", "--show-current"]);
    // a's work lands.
    let a = sb.wt("a");
    let alice = ClaudeAgent::new(&sb, "s-alice", &a).env(env::AGENT, "alice");
    alice.edit("src/app.py", "    return a\n", "    return a + 1\n");
    alice.commit("foo adds one");
    let init = git(&sb.main, &["rev-parse", "main"]);
    let r = land(&sb, &a, NO_ARGS);
    assert_eq!(r.result, "landed", "{:#}", r.raw);
    let landed = git(&sb.main, &["rev-parse", "main"]);
    let txn = state(&sb, &sb.main, &["--work", "a"])["work"]["txn"].as_i64().unwrap();

    // The move, as a's landing.
    let moves = events_of(&sb, &sb.main, "target-moved");
    assert_eq!(moves.len(), 1, "{moves:#?}");
    let m = &moves[0];
    assert!(m["work"].is_null(), "a repository's event: {m:#}");
    assert_eq!((m["level"].as_str(), m["target"].as_str(), m["from"].as_str(), m["to"].as_str(), m["commits"].as_i64()), (Some("inner"), Some("main"), Some(init.as_str()), Some(landed.as_str()), Some(1)), "{m:#}");
    assert!(m["who"].as_str().is_some_and(|w| w.contains("alice")), "{m:#}");
    assert!(m["sentence"].as_str().is_some_and(|s| s.contains("landed")), "the landing's sentence: {m:#}");
    assert_eq!(m["landing"]["txn"], txn, "{m:#}");
    // The workspace with no work: a `state` event of its branch, behind by that landing.
    let of_w = |tip: &str| -> Option<Value> {
        events_of(&sb, &sb.main, "state").into_iter().rev().find(|e| e["state"]["work"]["branch"] == wbranch.as_str()).filter(|e| e["state"]["targetTip"] == tip)
    };
    let e = of_w(&landed).unwrap_or_else(|| panic!("no state of {wbranch}: {:#?}", events_of(&sb, &sb.main, "state")));
    assert!(e["work"].is_null(), "no work: {e:#}");
    assert_eq!((e["state"]["level"].as_str(), e["state"]["work"]["txn"].clone(), e["state"]["work"]["workspaceName"].as_str()), (Some("inner"), Value::Null, Some("w")), "{e:#}");
    assert_eq!((n(&e["state"]["behind"]["count"]), &e["state"]["behind"]["commits"][0]["landing"]["txn"]), (2, &json!(txn)), "alice's commit and its landing: {e:#}");

    // No work open now. A commit on main outside mascc, with `mascc serve` watching: the move, by its author.
    assert!(sb.sql("SELECT id FROM txn WHERE status = 'open'", &[]).is_empty(), "no work is open");
    let server = Server::start(&sb, &["--tick", "20"]);
    let pushed = commit_on_main(&sb, "README.md", "# demo, renamed\n", "readme");
    let m = until("the second move", || events_of(&sb, &sb.main, "target-moved").get(1).cloned());
    assert_eq!((m["from"].as_str(), m["to"].as_str(), m["commits"].as_i64()), (Some(landed.as_str()), Some(pushed.as_str()), Some(1)), "{m:#}");
    assert_eq!(m["who"].as_str(), Some(git(&sb.main, &["log", "-1", "--format=%an"]).as_str()), "its author: {m:#}");
    assert_eq!((m["sentence"].clone(), m["landing"].clone()), (Value::Null, Value::Null), "not a landing: {m:#}");
    // The branch with no work, and the work that landed, hear it too.
    let e = until("w's state at the new tip", || of_w(&pushed));
    assert_eq!(n(&e["state"]["behind"]["count"]), 3, "{e:#}");
    until("the landed work's state at the new tip", || recorded(&sb).into_iter().rev().find(|(t, v)| *t == txn && v["targetTip"] == pushed.as_str()));
    // Once: the watcher's later looks record nothing more.
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert_eq!(events_of(&sb, &sb.main, "target-moved").len(), 2);
    server.stop();
}

/// A landing in progress is seen as such, by whom, until it ends; a landing mascc makes on its own
/// (`automation.landing: auto`) is `landed` by mascc's automatic landing.
#[test]
fn a_landing_in_progress_then_one_mascc_made_by_itself() {
    let sb = Sandbox::new();
    let a = sb.wt("a");
    let go = sb.base.join("go");
    // The landing's check waits until the test lets it finish.
    let wait = format!("while [ ! -f {} ]; do sleep 0.05; done", go.display());
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual" }, "landing": { "checks": [wait] } }));
    let alice = ClaudeAgent::new(&sb, "s-alice", &a).env(env::AGENT, "alice");
    alice.edit("src/app.py", "    return a\n", "    return a + 1\n");
    alice.commit("foo adds one");
    let mut land = std::process::Command::new(&sb.bin[0]);
    land.args(&sb.bin[1..]).args(["land", "--json"]).current_dir(&a).env_clear().envs(sb.process_env(&[])).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let mut child = land.spawn().unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut seen = None;
    while std::time::Instant::now() < until {
        let s = state(&sb, &sb.main, &["--work", "a"]);
        if s["landing"]["status"] == "in-progress" {
            seen = Some(s);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::fs::write(&go, "").unwrap();
    assert!(child.wait().unwrap().success());
    let s = seen.expect("the landing was seen in progress");
    assert_eq!((s["landing"]["by"].as_str(), s["landing"]["target"].as_str()), (Some("mascc land"), Some("main")), "{s:#}");
    assert!(s["landing"]["since"].is_i64());
    // Recorded as it started: an event says so too.
    let states: Vec<Value> = recorded(&sb).into_iter().map(|(_, v)| v).collect();
    assert!(states.iter().any(|v| v["landing"]["status"] == "in-progress"), "{states:#?}");
    assert_eq!(state(&sb, &sb.main, &["--work", "a"])["landing"]["status"], "landed");

    // mascc lands b's work by itself, at its commit: landed, by mascc's automatic landing.
    write_local_policy(&sb, &json!({ "automation": { "landing": "auto" } }));
    let b = sb.wt("b");
    let bob = ClaudeAgent::new(&sb, "s-bob", &b).env(env::AGENT, "bob").env(env::DAEMON, "sync");
    bob.edit("README.md", "# demo", "# demo, by bob");
    let s = state(&sb, &b, &[]);
    assert_eq!(s["lander"], json!({ "by": "mascc", "when": "auto", "else": "agent", "policy": "automation.landing" }));
    bob.commit("readme by bob");
    let s = state(&sb, &sb.main, &["--work", "b"]);
    assert_eq!(s["landing"]["status"], "landed", "{s:#}");
    assert_eq!(s["landing"]["by"], "mascc's automatic landing (automation.landing: auto)", "{s:#}");
    assert_eq!(s["landing"]["commit"], git(&sb.main, &["rev-parse", "main"]).as_str());
}

/// `signals.events: owners`: another user gets a work's state without what it changes (`ahead`, `fits`), and so does
/// its `state` event; its owner and an observer get all of it.
#[test]
fn privacy_another_user_gets_the_state_without_what_the_work_changes() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &json!({ "automation": { "sync": "off" }, "signals": { "events": "owners", "observers": ["carol"] } }));
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    let alice = ClaudeAgent::new(&sb, "s-alice", &a).env(env::AGENT, "alice").env(env::OWNER, "alice");
    let bob = ClaudeAgent::new(&sb, "s-bob", &b).env(env::AGENT, "bob").env(env::OWNER, "bob");
    alice.edit("src/app.py", "    return a\n", "    return a + 1\n");
    alice.commit("foo adds one");
    bob.edit("README.md", "# demo", "# demo, by bob");
    bob.commit("readme by bob");
    let mine = state(&sb, &sb.main, &["--work", "a", "--as", "alice"]);
    assert_eq!(mine["work"]["owner"], "alice", "{mine:#}");
    assert_eq!(n(&mine["ahead"]["count"]), 1);
    assert!(mine.get("private").is_none(), "{mine:#}");
    let theirs = state(&sb, &sb.main, &["--work", "a", "--as", "bob"]);
    assert_eq!((theirs["ahead"].clone(), theirs["fits"].clone()), (Value::Null, Value::Null), "{theirs:#}");
    assert_eq!(theirs["private"], json!(["ahead", "fits"]));
    assert_eq!(n(&theirs["behind"]["count"]), 0, "the target is no one's: {theirs:#}");
    assert_eq!(theirs["landing"]["status"], "none");
    assert_eq!(state(&sb, &sb.main, &["--work", "a", "--as", "carol"])["ahead"]["count"], 1, "an observer sees it");

    // Bob's work lands: alice's state is recorded (now behind); bob sees that event without what alice changes.
    let r = land(&sb, &b, NO_ARGS);
    assert_eq!(r.result, "landed", "{:#}", r.raw);
    let txn = mine["work"]["txn"].as_i64().unwrap().to_string();
    let events = |user: &str| -> Vec<Value> {
        let r = sb.mascc(&["events", "--json", "--kinds", "state", "--txn", &txn, "--as", user], &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        r.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    };
    let to_bob = events("bob");
    let last = to_bob.last().unwrap_or_else(|| panic!("no state event of alice's work"));
    assert_eq!(n(&last["state"]["behind"]["count"]), 2, "{last:#}");
    assert_eq!((last["state"]["ahead"].clone(), last["state"]["private"].clone()), (Value::Null, json!(["ahead", "fits"])), "{last:#}");
    let to_alice = events("alice");
    assert_eq!(n(&to_alice.last().unwrap()["state"]["ahead"]["count"]), 1);
    assert_eq!(to_alice.len(), to_bob.len(), "the same events, with less in them");
    // Landed work is on the target: never private.
    let landed = state(&sb, &sb.main, &["--work", "b", "--as", "alice"]);
    assert!(landed.get("private").is_none() && landed["landing"]["status"] == "landed", "{landed:#}");
}

// ---------------------------------------------------------------- the outer level

const H: &str = "# helpers\n\n\ndef h0(x):\n    return x + 7\n";
const OUTER_FILES: &[(&str, &str)] = &[("lib/__init__.py", ""), ("lib/h.py", H), ("README.md", "# demo\n")];

/// One person's machine: its own HOME and state directory, and a clone of the shared remote on the person's branch.
struct Machine {
    name: String,
    author: String,
    home: std::path::PathBuf,
    repo: std::path::PathBuf,
}

impl Machine {
    fn env(&self) -> Vec<(String, String)> {
        vec![("HOME".into(), self.home.s().into()), (env::HOME.into(), self.home.join(".mascc").s().into()), (env::MACHINE.into(), self.name.clone())]
    }

    fn mascc<A: AsRef<str>>(&self, sb: &Sandbox, args: &[A]) -> Run {
        let env = self.env();
        let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        sb.mascc_with(args, &self.repo, None, &pairs)
    }

    fn state(&self, sb: &Sandbox, args: &[&str]) -> Value {
        let r = self.mascc(sb, &argv![&["state", "--json"], args]);
        assert_eq!(r.code, 0, "mascc state {args:?} on {}: {}{}", self.name, r.stderr, r.stdout);
        serde_json::from_str(&r.stdout).unwrap()
    }

    fn commit(&self, msg: &str) -> String {
        git(&self.repo, &["add", "-A"]);
        let author = format!("{} <{}@example.com>", self.author, self.author.to_lowercase());
        git(&self.repo, &["commit", "-q", "--author", &author, "-m", msg]);
        git(&self.repo, &["rev-parse", "HEAD"])
    }
}

fn machine(sb: &Sandbox, remote: &Path, name: &str, author: &str, branch: &str, setup: bool) -> Machine {
    let home = sb.base.join(name).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = sb.base.join(name).join("repo");
    git(&sb.base, &["clone", "-q", remote.s(), repo.s()]);
    let repo = repo.canonicalize().unwrap();
    git(&repo, &["checkout", "-q", "-b", branch]);
    git(&repo, &["push", "-q", "-u", "origin", branch]);
    let m = Machine { name: name.into(), author: author.into(), home, repo };
    if setup {
        let r = m.mascc(sb, &["setup", "--no-hooks"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
    }
    m
}

/// Two clones of one shared remote, no shared store. Alice (mascc set up) publishes her branch's summary; Bob has
/// nothing but git (mascc not enabled: no store). From the fetched refs and the summary alone, Bob's `mascc state`
/// says where Alice's branch stands (ahead, fits with his own, landed once it is merged on the host), what it cannot
/// know (uncommitted work, landing attempts), and as of which refs; his own branch is behind main once hers lands.
/// Alice's fetch records her branch's outer state as a `state` event (no work).
#[test]
fn the_outer_level_from_refs_and_a_summary_alone_two_clones_no_shared_store() {
    let sb = Sandbox::with(RepoOptions::new().files(OUTER_FILES).workspaces(&[]).no_setup());
    let remote = sb.base.join("remote.git");
    git(&sb.base, &["clone", "-q", "--bare", sb.main.s(), remote.s()]);
    let alice = machine(&sb, &remote, "m-alice", "Alice", "feature/alice", true);
    let bob = machine(&sb, &remote, "m-bob", "Bob", "feature/bob", false);

    std::fs::write(alice.repo.join("lib/h.py"), H.replace("x + 7", "x + 8")).unwrap();
    let tip = alice.commit("h0 adds eight");
    git(&alice.repo, &["push", "-q", "origin", "feature/alice"]);
    let p = alice.mascc(&sb, &["branch", "publish", "--json"]);
    assert_eq!(p.code, 0, "{}{}", p.stdout, p.stderr);
    // Bob's own change to the same line, committed, not pushed.
    std::fs::write(bob.repo.join("lib/h.py"), H.replace("x + 7", "x + 9")).unwrap();
    bob.commit("h0 adds nine");
    git(&bob.repo, &["fetch", "-q", "origin", "+refs/mascc/obs/*:refs/mascc/fetched/origin/*", "+refs/heads/*:refs/remotes/origin/*"]);

    let s = bob.state(&sb, &["--work", "feature/alice"]);
    assert_eq!(s["level"], "outer", "no store on Bob's machine: {s:#}");
    assert_eq!((s["work"]["branch"].as_str(), s["work"]["author"]["name"].as_str(), s["work"]["published"].as_bool()), (Some("feature/alice"), Some("Alice"), Some(true)), "{s:#}");
    assert_eq!((s["target"].as_str(), s["head"].as_str()), (Some("main"), Some(tip.as_str())), "{s:#}");
    assert_eq!((n(&s["ahead"]["count"]), n(&s["behind"]["count"])), (1, 0), "{s:#}");
    assert_eq!(strs(&s["ahead"]["files"]), ["lib/h.py"]);
    assert_eq!(s["ahead"]["uncommitted"], Value::Null, "not published: unknown");
    assert_eq!(s["fits"]["clean"], true, "with main: {s:#}");
    assert_eq!(s["landing"]["status"], "none");
    assert_eq!(s["unknown"], json!(["uncommitted", "fits.uncommitted", "landingAttempts"]));
    assert_eq!(s["lander"]["by"], "owner");
    let refs = s["asOf"]["refs"].as_object().unwrap();
    assert_eq!(refs.get("refs/remotes/origin/feature/alice").and_then(Value::as_str), Some(tip.as_str()), "{s:#}");
    assert!(refs.contains_key("refs/remotes/origin/main") && refs.contains_key("refs/mascc/fetched/origin/feature/alice"), "{s:#}");
    assert!(s["asOf"]["fetchedAt"].is_i64(), "{s:#}");
    // Every branch with a summary, and Bob's own (his local branch: his commit is not on the remote, said so).
    let all = bob.state(&sb, &["--all"]);
    let branches: Vec<&str> = all.as_array().unwrap().iter().filter_map(|x| x["work"]["branch"].as_str()).collect();
    assert_eq!(branches, ["feature/bob", "feature/alice"], "{all:#}");
    assert_eq!(all[0]["work"]["published"], false);
    let inner = bob.mascc(&sb, &["state", "--level", "inner"]);
    assert_eq!(inner.code, 1, "{}", inner.stdout);
    assert!(inner.stderr.contains("needs mascc enabled"), "{}", inner.stderr);

    // Alice's branch merged on the host: landed, as the merge commit; Bob's own branch is now behind main, by the
    // landing of feature/alice, and no longer fits (both changed h0's line).
    let host = sb.base.join("host");
    git(&sb.base, &["clone", "-q", remote.s(), host.s()]);
    git(&host, &["merge", "-q", "--no-ff", "--no-edit", "origin/feature/alice"]);
    git(&host, &["push", "-q", "origin", "main"]);
    let merge = git(&host, &["rev-parse", "HEAD"]);
    git(&bob.repo, &["fetch", "-q", "origin", "+refs/mascc/obs/*:refs/mascc/fetched/origin/*", "+refs/heads/*:refs/remotes/origin/*"]);
    let s = bob.state(&sb, &["--work", "feature/alice"]);
    assert_eq!((s["landing"]["status"].as_str(), s["landing"]["commit"].as_str()), (Some("landed"), Some(merge.as_str())), "{s:#}");
    let mine = bob.state(&sb, &[]);
    assert_eq!((mine["work"]["branch"].as_str(), n(&mine["behind"]["count"])), (Some("feature/bob"), 2), "{mine:#}");
    assert_eq!(mine["behind"]["commits"][0]["landing"]["sentence"], "feature/alice landed in main.", "{mine:#}");
    assert_eq!(mine["behind"]["by"], json!(["feature/alice (Alice)"]), "{mine:#}");
    assert_eq!(mine["fits"]["clean"], false, "{mine:#}");
    assert_eq!(mine["fits"]["units"][0]["path"], "lib/h.py");
    assert_eq!(strs(&mine["fits"]["units"][0]["symbols"]), ["h0"], "{mine:#}");

    // Alice's machine fetches: her branch's outer state is a `state` event, with no work.
    let f = alice.mascc(&sb, &["branch", "fetch", "--json"]);
    assert_eq!(f.code, 0, "{}{}", f.stdout, f.stderr);
    let r = alice.mascc(&sb, &["events", "--json", "--kinds", "state"]);
    let es: Vec<Value> = r.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let outer = es.iter().find(|e| e["state"]["level"] == "outer").unwrap_or_else(|| panic!("{}{}", r.stdout, r.stderr));
    assert!(outer["work"].is_null(), "{outer:#}");
    assert_eq!((outer["state"]["work"]["branch"].as_str(), outer["state"]["landing"]["status"].as_str()), (Some("feature/alice"), Some("landed")), "{outer:#}");
    // Unchanged on the next fetch: no new event.
    alice.mascc(&sb, &["branch", "fetch", "--json"]);
    let again = alice.mascc(&sb, &["events", "--json", "--kinds", "state"]);
    assert_eq!(again.stdout.lines().count(), es.len(), "{}", again.stdout);
    // The fetch also said that main moved, with no work open anywhere: as the landing of feature/alice.
    let r = alice.mascc(&sb, &["events", "--json", "--kinds", "target-moved"]);
    let moves: Vec<Value> = r.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(moves.len(), 1, "once, though fetched twice: {}{}", r.stdout, r.stderr);
    let m = &moves[0];
    assert!(m["work"].is_null(), "{m:#}");
    let init = git(&sb.main, &["rev-parse", "main"]);
    assert_eq!((m["level"].as_str(), m["target"].as_str(), m["from"].as_str(), m["to"].as_str()), (Some("outer"), Some("main"), Some(init.as_str()), Some(merge.as_str())), "{m:#}");
    assert_eq!((m["who"].as_str(), m["sentence"].as_str()), (Some("feature/alice (Alice)"), Some("feature/alice landed in main.")), "{m:#}");
}

// ---------------------------------------------------------------- the cost

/// What `fits` (and the whole state) costs at a landing: a repository of 3,000 files, ten open works (half with
/// uncommitted changes, one that will not fit), one landing. The landing records every open work's state; its time is
/// printed (MASCC_STATE_TIMING) and bounded. Run with --nocapture to see the numbers.
#[test]
fn the_state_of_ten_open_works_at_a_landing_in_a_repository_of_three_thousand_files() {
    let mut files: Vec<(String, String)> = vec![("README.md".into(), "# big\n".into())];
    for d in 0..30 {
        for m in 0..100 {
            files.push((format!("src/d{d:02}/m{m:03}.py"), format!("def f{m}(x):\n    return x + {m}\n\n\ndef g{m}(x):\n    return f{m}(x) * {d}\n")));
        }
    }
    let names: Vec<String> = (0..10).map(|i| format!("w{i}")).chain(["lander".to_string()]).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let sb = Sandbox::with(RepoOptions::new().files(&files).workspaces(&refs));
    write_local_policy(&sb, &json!({ "automation": { "landing": "manual", "sync": "off" } }));
    for i in 0..10 {
        let wt = sb.wt(&format!("w{i}"));
        let agent = ClaudeAgent::new(&sb, &format!("s-w{i}"), &wt);
        // w0 changes the line the landing changes: it will not fit.
        let path = if i == 0 { "src/d00/m000.py".to_string() } else { format!("src/d{:02}/m{:03}.py", i, i) };
        agent.edit(&path, "    return x + ", "    return 1 + x + ");
        agent.commit(&format!("w{i}"));
        if i % 2 == 1 {
            agent.edit(&format!("src/d{:02}/m{:03}.py", 20 + i, i), "* ", "* 2 * ");
        }
    }
    let lander = sb.wt("lander");
    let l = ClaudeAgent::new(&sb, "s-lander", &lander);
    l.edit("src/d00/m000.py", "    return x + 0", "    return x - 0");
    l.commit("lander");
    let started = std::time::Instant::now();
    let r = sb.mascc_with(&["land", "--json"], &lander, None, &[("MASCC_STATE_TIMING", "1")]);
    let landing_ms = started.elapsed().as_millis();
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let line = r.stderr.lines().find(|l| l.contains("work state of")).unwrap_or_else(|| panic!("no timing: {}", r.stderr));
    let ms: u128 = line.rsplit(": ").next().unwrap().trim_end_matches(" ms").parse().unwrap();
    println!("[state cost] {line}; the whole landing {landing_ms} ms");
    assert!(line.contains("of 11 works"), "{line}");
    // Every open work heard it, and its state is right.
    let all = state(&sb, &sb.main, &["--all"]);
    let all = all.as_array().unwrap();
    assert_eq!(all.len(), 10, "{all:#?}");
    for s in all {
        assert_eq!(n(&s["behind"]["count"]), 2, "{s:#}");
        let w = s["work"]["workspaceName"].as_str().unwrap();
        assert_eq!(s["fits"]["clean"], json!(!w.ends_with("w0")), "{s:#}");
    }
    // Asked again: the fits come from what the landing recorded (same tips).
    let started = std::time::Instant::now();
    state(&sb, &sb.main, &["--all"]);
    println!("[state cost] mascc state --all after the landing: {} ms", started.elapsed().as_millis());
    // Generous: the suite runs on loaded machines (the number is printed above).
    assert!(ms < 20_000, "the states of 11 works took {ms} ms");
}
