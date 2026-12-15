//! Conformance: leases and the store's revision as `status --json` and `check --json` show them. A
//! session's first event leases its work for lease.ttl (30 min by default); each later event renews it, at most once per
//! tenth of the TTL (the store's txn.lease_expires_at and lease_rev); check findings carry the revision they were
//! computed at.
//!
//! Expiry, with the clock set per hook event and per command (MASCC_NOW, spec/gaps.md U2 and U20): the first mascc
//! process after a lease ran out (any command, or any hook event) expires the work: still open, not aborted, its write
//! locks released; agents that read its unlanded changes are told it may not land; its session, when it comes back, is told
//! once that it lost its locks; it can still land; prepared work doesn't expire. A work that, when it expires, holds a
//! task's reservation, has a dirty reader and a prepared peer all at once: the reservation (a starving task's, which only
//! repeated rejections make) is seeded (Sandbox.seed, spec/gaps.md U21).

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::scenario::{commit_all, land, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const MIN: i64 = 60_000;
/// A fixed "now" for the start of each scenario: Date.UTC(2026, 10, 2, 9, 0, 0).
const T0: i64 = 1_793_610_000_000;

fn rx(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("regex {s}: {e}"))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(rx(pattern).is_match(text), "/{pattern}/ in:\n{text}");
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not an integer: {v}"))
}

/// Every mascc process the sandbox runs from now on (hook events and commands) sees `t` as now.
fn at(sb: &Sandbox, t: i64) {
    sb.set_env(env::NOW, t.to_string());
}

fn leases(sb: &Sandbox) -> Value {
    sb.json(cmd::STATUS, &sb.main)
}

fn lease_of(sb: &Sandbox, txn: i64) -> Option<Value> {
    leases(sb)["leases"].as_array().unwrap().iter().find(|l| l["txnId"] == json!(txn)).cloned()
}

fn lease_state(sb: &Sandbox, txn: i64) -> Option<Value> {
    lease_of(sb, txn).map(|l| l["state"].clone())
}

fn txn_of(sb: &Sandbox, wt: &std::path::Path) -> i64 {
    int(&sb.sql("SELECT id FROM txn_workspace WHERE locator = ? AND status = 'open' ORDER BY id DESC", &[json!(wt.s())])[0]["id"])
}

fn txn_row(sb: &Sandbox, id: i64) -> Value {
    sb.sql("SELECT status, lease_expires_at, lease_rev FROM txn WHERE id = ?", &[json!(id)]).remove(0)
}

/// The hook output's permissionDecision field, as it is (TS: `output?.permissionDecision`).
fn decision_field(r: &HookResult) -> Option<&Value> {
    r.output.as_ref()?.get("permissionDecision")
}

/// A PreToolUse alone (the tool never runs): the permission decision for an Edit of `rel`.
fn edit_decision(a: &ClaudeAgent, rel: &str, id: &str) -> Option<Value> {
    let file = a.cwd.join(rel);
    let r = a.sb.hook(&json!({
        "session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_input": {"file_path": file.s(), "old_string": "#", "new_string": "##"}, "tool_use_id": id,
    }));
    decision_field(&r).cloned()
}

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n";
const V2: &str = "def area(width, height, unit):\n    return (width * height, unit)\n";
const REPORT: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3, \"m\")[0]\n";

// TS: 'status --json and check --json show the store revision and each transaction\'s lease; check findings carry asOf'
#[test]
fn status_and_check_show_the_store_revision_and_each_lease_check_findings_carry_as_of() {
    let sb = Sandbox::new();
    let before = now_ms();
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).read("README.md");
    sb.write_file(&sb.main, "README.md", "# changed\n");
    let status = sb.json(cmd::STATUS, &sb.main);
    assert!(status["db"]["revision"].is_number(), "{}", status["db"]);
    let ls = status["leases"].as_array().unwrap();
    assert_eq!(ls.len(), 1);
    let lease = &ls[0];
    assert_eq!(lease["workspace"], json!(sb.wt("a").s()));
    assert_eq!(lease["state"], "active");
    let expires = int(&lease["expiresAt"]);
    assert!(expires >= before + 30 * 60_000 && expires <= now_ms() + 30 * 60_000, "leased for lease.ttl (30m by default)");
    assert!(int(&lease["renewedAt"]) <= int(&status["db"]["revision"]), "renewedAt is a revision");
    let txn = sb.sql("SELECT id FROM txn_workspace WHERE locator = ? AND status = 'open'", &[json!(sb.wt("a").s())]);
    assert_eq!(lease["txnId"], txn[0]["id"]);
    let check = sb.json_codes(&argv![cmd::CHECK, "--live"], sb.wt("a"), &[0, 1]);
    assert!(int(&check["revision"]) >= int(&status["db"]["revision"]));
    assert_eq!(check["transactions"][0]["lease"]["expiresAt"], lease["expiresAt"]);
    for f in check["transactions"][0]["findings"].as_array().unwrap() {
        assert_eq!(f["asOf"], check["revision"]);
    }
}

// TS: 'a session\'s events renew its lease at most once per tenth of lease.ttl'
#[test]
fn a_sessions_events_renew_its_lease_at_most_once_per_tenth_of_lease_ttl() {
    let sb = Sandbox::new();
    local_policy(&sb, &json!({"lease": {"ttl": "10m"}}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    at(&sb, T0);
    alice.read("README.md");
    let id = txn_of(&sb, &sb.wt("a"));
    let first = txn_row(&sb, id);
    assert_eq!(first["lease_expires_at"], json!(T0 + 10 * MIN), "the first event leases it for lease.ttl");
    assert_eq!(lease_of(&sb, id).map(|l| l["expiresAt"].clone()), Some(json!(T0 + 10 * MIN)));
    // Within a tenth of the TTL (1 min) of the last renewal: not renewed (no write, no new revision).
    for t in [T0 + 30_000, T0 + MIN] {
        at(&sb, t);
        alice.read("README.md");
        assert_eq!(txn_row(&sb, id), first, "an event at +{}s does not renew", (t - T0) / 1000);
    }
    at(&sb, T0 + MIN + 1);
    alice.read("README.md");
    let second = txn_row(&sb, id);
    assert_eq!(second["lease_expires_at"], json!(T0 + MIN + 1 + 10 * MIN), "more than a tenth later: renewed from now");
    assert!(int(&second["lease_rev"]) > int(&first["lease_rev"]), "the renewal has a later revision");
    at(&sb, T0 + 2 * MIN);
    alice.read("README.md");
    assert_eq!(txn_row(&sb, id), second);
    // A call every 20 s for 5 minutes: one renewal per minute or so, not one per event.
    let mut seen = BTreeSet::new();
    let mut t = T0 + 2 * MIN + 20_000;
    while t <= T0 + 7 * MIN {
        at(&sb, t);
        alice.read("README.md");
        seen.insert(int(&txn_row(&sb, id)["lease_expires_at"]));
        t += 20_000;
    }
    assert!(seen.len() >= 4 && seen.len() <= 5, "{} renewals in 5 minutes", seen.len());
}

// TS: 'a lease that runs out: the work is expired, not aborted; its write locks are released; its session is told once, and does not get them back'
#[test]
fn a_lease_that_runs_out_expired_not_aborted_locks_released_told_once_not_given_back() {
    let sb = Sandbox::new();
    // README.md is locked for 1h after its writer's last activity; the lease is 10m: only the expiry releases it early.
    local_policy(
        &sb,
        &json!({"lease": {"ttl": "10m"}, "path_rules": [{"paths": ["README.md"], "on_conflict": "deny", "lease_ttl": "1h"}]}),
    );
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    at(&sb, T0);
    assert_eq!(decision_field(&alice.edit("README.md", "# demo", "# alice").pre), None);
    let id = txn_of(&sb, &sb.wt("a"));
    at(&sb, T0 + 9 * MIN);
    assert_eq!(edit_decision(&bob, "README.md", "toolu_lease_bob_1"), Some(json!("deny")), "alice holds the lock");
    assert_eq!(lease_state(&sb, id), Some(json!("active")), "a command before the expiry changes nothing");

    // A command run after the lease ran out notices it.
    at(&sb, T0 + 10 * MIN + 1);
    let lease = lease_of(&sb, id).unwrap();
    assert_eq!(
        json!({"state": lease["state"], "expiresAt": lease["expiresAt"]}),
        json!({"state": "expired", "expiresAt": T0 + 10 * MIN})
    );
    let check = sb.json_codes(&argv![cmd::CHECK, "--live"], sb.wt("a"), &[0, 1]);
    let mine = check["transactions"].as_array().unwrap().iter().find(|t| t["txn"]["id"] == json!(id)).map(|t| t["lease"].clone());
    assert_eq!(mine, Some(json!({"state": "expired", "expiresAt": T0 + 10 * MIN, "renewedAt": lease["renewedAt"]})));
    assert_eq!(txn_row(&sb, id)["status"], "open", "expired, not aborted");
    let events = sb.sql(
        "SELECT kind, ts, detail_json AS d FROM txn_event WHERE txn_id = ? AND kind IN ('expire', 'abort')",
        &[json!(id)],
    );
    let events: Vec<Value> = events
        .iter()
        .map(|e| {
            let d: Value = serde_json::from_str(e["d"].as_str().unwrap()).unwrap();
            json!([e["kind"], e["ts"], d["reason"]])
        })
        .collect();
    assert_eq!(events, vec![json!(["expire", T0 + 10 * MIN + 1, "lease_expired"])]);
    at(&sb, T0 + 12 * MIN);
    leases(&sb);
    assert_eq!(
        sb.sql("SELECT 1 FROM txn_event WHERE txn_id = ? AND kind = 'expire'", &[json!(id)]).len(),
        1,
        "noticing again does nothing"
    );

    // The lock is released: bob may write README.md now (and so holds it).
    assert_eq!(decision_field(&bob.edit("README.md", "# demo", "# bob").pre), None, "the expiry released the lock");

    // Alice comes back: the same work, active again. What she is told waits for her next write (spec/hooks.md "After a
    // pause"): a read says nothing.
    at(&sb, T0 + 13 * MIN);
    let back = alice.read("README.md");
    assert_eq!(txn_of(&sb, &sb.wt("a")), id, "the same work");
    assert_eq!(lease_state(&sb, id), Some(json!("active")));
    assert_eq!(txn_row(&sb, id)["lease_expires_at"], json!(T0 + 23 * MIN));
    let post_ctx = back.post.as_ref().map(|p| p.context.clone()).unwrap_or_default();
    assert!(!rx("idle").is_match(&back.pre.context) && !rx("idle").is_match(&post_ctx), "not at a read: {}{post_ctx}", back.pre.context);
    // The lock is not given back: bob, who wrote since, holds it; alice's old write holds nothing. A denied write
    // carries nothing either (its context may not reach the model).
    at(&sb, T0 + 14 * MIN);
    assert_eq!(edit_decision(&alice, "README.md", "toolu_lease_alice_2"), Some(json!("deny")), "bob holds it now");
    // Her next write: what bob changed meanwhile in the file she had edited, in plain words, and what to do.
    let w = alice.write("NOTES.md", "notes\n");
    let said = format!("{}\n{}", w.pre.context, w.post.as_ref().map(|p| p.context.clone()).unwrap_or_default());
    assert!(
        w.pre.context.contains(
            "While this work was idle, agent bob changed README.md line 1, which you had edited. Account for what they changed before you change it: \
             their change is not in your workspace yet, and both works meet when the second one lands."
        ),
        "{said}"
    );
    let note = w.pre.context.lines().find(|l| l.contains("While this work was idle")).unwrap();
    for word in ["txn", "lease", "lock", "reservation"] {
        assert!(!note.to_lowercase().contains(word), "no store words ({word}): {note}");
    }
    assert!(!rx("idle").is_match(&alice.write("NOTES.md", "notes 2\n").context), "told once");
}

// A work that comes back after a pause in which nobody changed what it had read or edited is told nothing at all.
#[test]
fn a_pause_in_which_nobody_changed_the_works_files_is_not_mentioned() {
    let sb = Sandbox::new();
    local_policy(&sb, &json!({"lease": {"ttl": "10m"}}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    let id = txn_of(&sb, &sb.wt("a"));
    at(&sb, T0 + 20 * MIN);
    leases(&sb);
    assert_eq!(lease_state(&sb, id), Some(json!("expired")));
    bob.write("OTHER.md", "bob\n");
    at(&sb, T0 + 21 * MIN);
    let r = alice.edit("README.md", "# alice", "# alice again");
    assert_eq!(lease_state(&sb, id), Some(json!("active")));
    let said = format!("{}\n{}", r.pre.context, r.post.as_ref().map(|p| p.context.clone()).unwrap_or_default());
    assert!(!rx("idle|no activity").is_match(&said), "{said}");
}

// A new session whose first event lands in another, idle work (the main checkout's, after a cd or a read of a file
// there) did not lose anything: the work is active again, but the session is not told "your work had no activity".
#[test]
fn a_session_arriving_at_an_expired_work_is_not_told_it_lapsed() {
    let sb = Sandbox::new();
    local_policy(&sb, &json!({"lease": {"ttl": "10m"}}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    let id = txn_of(&sb, &sb.wt("a"));
    at(&sb, T0 + 40 * MIN);
    leases(&sb);
    assert_eq!(lease_state(&sb, id), Some(json!("expired")));
    // carol's first event is in alice's workspace.
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("a"));
    let first = carol.read("README.md");
    assert_eq!(lease_state(&sb, id), Some(json!("active")), "activity in the work renews it");
    let post_ctx = first.post.as_ref().map(|p| p.context.clone()).unwrap_or_default();
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    bob.edit("README.md", "# demo", "# bob");
    let w = carol.write("NOTES.md", "carol\n");
    let said = format!("{}\n{}\n{}", first.pre.context, post_ctx, w.pre.context);
    assert!(!rx("idle").is_match(&said), "{said}");
    // alice, who did work in it before it lapsed, is still told when hers is the event that makes it active again (at
    // her next write), about what bob changed in the file she had edited while her work was idle.
    at(&sb, T0 + 80 * MIN);
    leases(&sb);
    assert_eq!(lease_state(&sb, id), Some(json!("expired")));
    at(&sb, T0 + 81 * MIN);
    bob.edit("README.md", "# bob", "# bob again");
    at(&sb, T0 + 82 * MIN);
    assert!(!rx("idle").is_match(&alice.read("README.md").context));
    assert_match(&alice.write("NOTES.md", "alice\n").pre.context, r"While this work was idle, agent bob changed README\.md line 1, which you had edited\.");
}

// TS: 'a hook event (any session\'s) notices an expiry too; the expired work still lands'
#[test]
fn a_hook_event_notices_an_expiry_too_the_expired_work_still_lands() {
    let sb = Sandbox::new();
    local_policy(&sb, &json!({"lease": {"ttl": "10m"}}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    let id = txn_of(&sb, &sb.wt("a"));
    at(&sb, T0 + 11 * MIN);
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).read("README.md"); // bob's hook notices alice's lease ran out
    let ts = sb.sql("SELECT ts FROM txn_event WHERE txn_id = ? AND kind = 'expire'", &[json!(id)]).first().map(|r| r["ts"].clone());
    assert_eq!(ts, Some(json!(T0 + 11 * MIN)));
    commit_all(sb.wt("a"), "readme");
    assert_eq!(lease_state(&sb, id), Some(json!("expired")));
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(r.code, land::exit::LANDED, "{}", to_json(&r.raw));
    assert_eq!(r.result, land::LANDED);
    assert_eq!(txn_row(&sb, id)["status"], "committed");
}

// TS: 'prepared work does not expire: it keeps its write locks until it lands or is aborted'
#[test]
fn prepared_work_does_not_expire_it_keeps_its_write_locks_until_it_lands_or_is_aborted() {
    let sb = Sandbox::new();
    local_policy(
        &sb,
        &json!({"lease": {"ttl": "10m"}, "path_rules": [{"paths": ["README.md"], "on_conflict": "deny", "lease_ttl": "1h"}]}),
    );
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    commit_all(sb.wt("a"), "readme");
    let prep = sb.mascc(&argv![cmd::DONE, "--json"], sb.wt("a"));
    assert_eq!(prep.code, 0, "{}{}", prep.stderr, prep.stdout);
    let id = txn_of(&sb, &sb.wt("a"));
    at(&sb, T0 + 30 * MIN);
    assert_eq!(lease_state(&sb, id), Some(json!("active")), "prepared: not expired");
    assert_eq!(sb.sql("SELECT 1 FROM txn_event WHERE txn_id = ? AND kind = 'expire'", &[json!(id)]), Vec::<Value>::new());
    assert_eq!(
        edit_decision(&ClaudeAgent::new(&sb, "bob", sb.wt("b")), "README.md", "toolu_prep_bob"),
        Some(json!("deny")),
        "its lock is held"
    );
}

fn expired_warning(id: i64) -> String {
    format!(
        r"txn #{id}, .*, has expired: its owner stopped working on it, so it may not land\. You read its uncommitted changes: [^\n]*src/geometry\.py\. "
    )
}

const USES_ITS_VERSION: &str = "Your code uses its version of area: it can land only after theirs, which may not happen";

// TS: 'an expiry tells the agents that read the work\'s unlanded changes that it may not land (their reads stay dirty); abort still aborts it'
#[test]
fn an_expiry_tells_the_agents_that_read_the_works_unlanded_code_that_it_may_not_land() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")]));
    local_policy(&sb, &json!({"lease": {"ttl": "10m"}}));
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    at(&sb, T0);
    alice.write("src/geometry.py", V2);
    let id = txn_of(&sb, &sb.wt("a"));
    // Bob reads alice's unlanded area in her workspace (a dirty read), and writes code that uses it; he keeps working.
    at(&sb, T0 + MIN);
    bob.read(sb.wt("a").join("src/geometry.py").s());
    bob.write("src/report.py", REPORT);
    bob.read("README.md");
    at(&sb, T0 + 5 * MIN);
    bob.read("README.md");
    at(&sb, T0 + 10 * MIN + 1);
    assert_eq!(lease_state(&sb, id), Some(json!("expired")));
    assert_eq!(lease_state(&sb, txn_of(&sb, &sb.wt("b"))), Some(json!("active")), "bob's work was renewed");
    at(&sb, T0 + 11 * MIN);
    let told = bob.read("README.md").context;
    assert_match(&told, &format!(r"- \[high\] {}", expired_warning(id)));
    assert_match(&told, USES_ITS_VERSION);
    assert!(!rx("never land").is_match(&told), "{told}");
    assert!(!rx("has expired").is_match(&bob.read("README.md").context), "once");
    let deps: Vec<Value> =
        sb.sql("SELECT dropped_warned FROM peek_dep WHERE peer_txn = ?", &[json!(id)]).iter().map(|r| r["dropped_warned"].clone()).collect();
    assert_eq!(deps, vec![json!(0)], "still a dirty read of open work");
    let abort = sb.mascc(&argv![cmd::DROP, "--txn", id.to_string(), "--json"], &sb.main);
    assert_eq!(abort.code, 0, "{}", abort.stderr);
    assert_eq!(txn_row(&sb, id)["status"], "aborted");
}

// TS: 'an expiry with everything at once (U21): the task\'s reservation is released, the dirty reader told, the prepared peer keeps its lease'
#[test]
fn an_expiry_with_everything_at_once_u21() {
    let sb = Sandbox::with(
        RepoOptions::new().files(&[("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")]).workspaces(&["a", "b", "c"]),
    );
    local_policy(&sb, &json!({"lease": {"ttl": "10m"}}));
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice").env(env::TASK, "task-a");
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    let carol = ClaudeAgent::new(&sb, "sess-carol", sb.wt("c")).env(env::AGENT, "carol");
    at(&sb, T0);
    alice.write("src/geometry.py", V2);
    let id = txn_of(&sb, &sb.wt("a"));
    assert_eq!(sb.sql("SELECT task_key FROM txn WHERE id = ?", &[json!(id)])[0]["task_key"], "task-a");
    // Its task starved earlier: a reservation (three rejections).
    sb.seed1(
        "INSERT INTO reservation (task_key, txn_id, paths_json, rejections, created_at) VALUES ('task-a', ?, '[]', 3, ?)",
        vec![json!(id), json!(T0)],
    );
    // Carol's work is prepared; bob reads alice's unlanded area and writes code that uses it, and keeps working.
    carol.edit("README.md", "# demo", "# carol");
    commit_all(sb.wt("c"), "readme");
    let prep = sb.mascc(&argv![cmd::DONE, "--json"], sb.wt("c"));
    assert_eq!(prep.code, 0, "{}{}", prep.stderr, prep.stdout);
    let prepared = txn_of(&sb, &sb.wt("c"));
    at(&sb, T0 + MIN);
    bob.read(sb.wt("a").join("src/geometry.py").s());
    bob.write("src/report.py", REPORT);
    let reader = txn_of(&sb, &sb.wt("b"));
    at(&sb, T0 + 5 * MIN);
    bob.read("README.md");

    at(&sb, T0 + 10 * MIN + 1);
    assert_eq!(lease_state(&sb, id), Some(json!("expired")));
    assert_eq!(txn_row(&sb, id)["status"], "open", "expired, not aborted");
    assert_eq!(lease_state(&sb, prepared), Some(json!("active")), "prepared: it keeps its locks until it lands");
    assert_eq!(lease_state(&sb, reader), Some(json!("active")));
    let res: Vec<Value> = sb
        .sql("SELECT released_at IS NOT NULL AS released, release_reason AS reason FROM reservation WHERE task_key = 'task-a'", &[])
        .iter()
        .map(|r| json!([r["released"], r["reason"]]))
        .collect();
    assert_eq!(res, vec![json!([1, "lease_expired"])]);
    let warned = sb.sql(
        "SELECT recipient_txn, kind, severity, message FROM notification WHERE source_txn = ? AND message LIKE ?",
        &[json!(id), json!("%has expired%")],
    );
    let w: Vec<Value> = warned.iter().map(|w| json!([w["recipient_txn"], w["kind"], w["severity"]])).collect();
    assert_eq!(w, vec![json!([reader, "dirty_read", "high"])]);
    let message = warned[0]["message"].as_str().unwrap();
    assert_match(message, &format!("^{}", expired_warning(id)));
    assert_match(message, USES_ITS_VERSION);
    let deps: Vec<Value> =
        sb.sql("SELECT dropped_warned FROM peek_dep WHERE peer_txn = ?", &[json!(id)]).iter().map(|r| r["dropped_warned"].clone()).collect();
    assert_eq!(deps, vec![json!(0)], "still a dirty read of open work");
    let abort = sb.mascc(&argv![cmd::DROP, "--txn", id.to_string(), "--json"], &sb.main);
    assert_eq!(abort.code, 0, "{}", abort.stderr);
    assert_eq!(txn_row(&sb, id)["status"], "aborted");
}
