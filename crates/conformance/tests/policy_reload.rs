//! Conformance: the policy changing while `mascc serve` runs (docs/configuration.md "Changing the policy while mascc
//! runs"; spec/grpc.md `ReloadPolicy`, "Events" `policy`).
//!
//! - isolation to awareness and back, with two works open: the works keep going (the same transactions, still open),
//!   the server notices each change by itself (a `policy` event, with what applies at once and what to new work), and
//!   the events subscriber of another owner starts and stops seeing the other work's attention accordingly; a replay
//!   shows what was shown live;
//! - `ReloadPolicy` and `mascc policy reload` say what changed, once; a policy that doesn't load is told once.

use std::time::Duration;

use mascc_conformance::sandbox_env::{write_local_policy, write_local_policy_text};
use mascc_conformance::*;
use serde_json::{json, Value};

fn to_json(v: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match &v.kind {
        Some(Kind::NullValue(_)) | None => Value::Null,
        Some(Kind::BoolValue(b)) => json!(b),
        Some(Kind::NumberValue(n)) => json!(n),
        Some(Kind::StringValue(s)) => json!(s),
        Some(Kind::ListValue(l)) => Value::Array(l.values.iter().map(to_json).collect()),
        Some(Kind::StructValue(s)) => fields(Some(s)),
    }
}

fn fields(s: Option<&prost_types::Struct>) -> Value {
    Value::Object(s.map(|s| s.fields.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()).unwrap_or_default())
}

fn owner(e: &pb::Event) -> &str {
    e.work.as_ref().map(|w| w.owner.as_str()).unwrap_or("")
}

/// (kind, owner) of each event.
fn seen(es: &[pb::Event]) -> Vec<(String, String)> {
    es.iter().map(|e| (e.kind.clone(), owner(e).to_string())).collect()
}

fn isolation() -> Value {
    json!({ "profile": "isolation", "automation": { "landing": "manual" } })
}

fn awareness() -> Value {
    json!({ "profile": "awareness", "automation": { "landing": "manual" } })
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

#[test]
fn isolation_to_awareness_and_back_with_two_works_open() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &isolation());
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a")).env(env::OWNER, "alice");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::OWNER, "bob");
    alice.read("src/app.py");
    bob.read("README.md");
    let works = sb.sql("SELECT id, status FROM txn ORDER BY id", &[]);
    assert_eq!(works.len(), 2, "two works open: {works:?}");

    // Bob's subscriber (another owner than alice), one event per call.
    let kinds = ["begun", "ended", "read", "wrote", "policy"].map(String::from).to_vec();
    let req = pb::EventsRequest { since: Some(0), as_user: Some("bob".into()), coalesce_ms: Some(0), kinds: kinds.clone(), ..Default::default() };
    let mut sub = g.events(req).unwrap();
    let first = stream_events(&sub.take(3, Duration::from_secs(10)));
    assert_eq!(seen(&first), [("begun", "alice"), ("begun", "bob"), ("read", "bob")].map(|(a, b)| (a.to_string(), b.to_string())), "{first:#?}");

    // Isolation → awareness: the server notices by itself (no call, no restart).
    write_local_policy(&sb, &awareness());
    let got = stream_events(&sub.until(Duration::from_secs(10), |r| stream_events(r).iter().any(|e| e.kind == "policy")));
    let policy = got.iter().find(|e| e.kind == "policy").expect("a policy event");
    assert!(policy.work.is_none(), "the repository's, no work's: {policy:?}");
    let f = fields(policy.fields.as_ref());
    assert_eq!((f["profile"].as_str(), f["by"].as_str()), (Some("awareness"), Some("watch")), "{f:#}");
    let changed = strings(&f["changed"]);
    for k in ["profile", "signals.delivery", "signals.events", "signals.sync_digest", "automation.lander"] {
        assert!(changed.iter().any(|c| c == k), "{k} changed: {f:#}");
        assert!(strings(&f["atOnce"]).iter().any(|c| c == k), "{k} applies at once: {f:#}");
    }
    assert_eq!(strings(&f["newWork"]), Vec::<String>::new(), "{f:#}");
    assert_eq!((f["before"]["signals.events"].as_str(), f["after"]["signals.events"].as_str()), (Some("owners"), Some("all")), "{f:#}");
    assert!(f["summary"].as_str().unwrap_or("").starts_with("The policy changed from the isolation profile to the awareness profile."), "{f:#}");
    assert!(got.iter().all(|e| owner(e) != "alice"), "alice's attention stayed hers until then: {got:#?}");

    // At once, for the work in progress: bob sees what alice reads now.
    alice.read("README.md");
    let now = stream_events(&sub.take(1, Duration::from_secs(10)));
    assert_eq!(seen(&now), [("read".to_string(), "alice".to_string())], "{now:#?}");
    let Some(pb::event::Body::Attention(a)) = &now[0].body else { panic!("{now:?}") };
    assert_eq!(a.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["README.md"]);

    // And back, told at once by ReloadPolicy (the tick may have seen it first: then the call recorded nothing).
    write_local_policy(&sb, &isolation());
    let r = g.ok("ReloadPolicy", |mut c| async move { c.reload_policy(pb::ReloadPolicyRequest {}).await });
    assert_eq!(r.profile, "isolation", "{r:?}");
    let back = stream_events(&sub.until(Duration::from_secs(10), |r| stream_events(r).iter().any(|e| e.kind == "policy")));
    let p2 = back.iter().filter(|e| e.kind == "policy").collect::<Vec<_>>();
    assert_eq!(p2.len(), 1, "one change, one event: {back:#?}");
    let f2 = fields(p2[0].fields.as_ref());
    assert_eq!(f2["profile"], "isolation");
    if r.changed {
        assert_eq!(f2["by"], "reload");
        assert!(r.keys.iter().any(|k| k == "signals.events") && r.at_once.iter().any(|k| k == "signals.events"), "{r:?}");
        assert_eq!(p2[0].revision, r.header.as_ref().unwrap().revision);
    }
    let again = g.ok("ReloadPolicy", |mut c| async move { c.reload_policy(pb::ReloadPolicyRequest {}).await });
    assert!(!again.changed && again.keys.is_empty(), "nothing new: {again:?}");

    // Alice's attention is hers again; bob's own read (a marker) comes, and nothing of alice before it.
    alice.read("src/app.py");
    alice.edit("src/app.py", "return a\n", "return a + 1\n");
    bob.read("src/app.py");
    let last = stream_events(&sub.until(Duration::from_secs(10), |r| stream_events(r).iter().any(|e| e.kind == "read" && owner(e) == "bob")));
    assert_eq!(seen(&last), [("read".to_string(), "bob".to_string())], "{last:#?}");

    // The works kept going: the same two, still open.
    assert_eq!(sb.sql("SELECT id, status FROM txn ORDER BY id", &[]), works);
    drop(sub);

    // A replay shows what was shown live: each event as the policy in force at its revision says.
    let replay = sb.mascc(&argv![cmd::EVENTS, "--as", "bob", "--coalesce", "0", "--kinds", "begun,ended,read,wrote,policy"], &sb.main);
    assert_eq!(replay.code, 0, "{}", replay.stderr);
    let replayed: Vec<(String, String)> = replay
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .map(|e| (e["kind"].as_str().unwrap_or("").to_string(), e["work"]["owner"].as_str().unwrap_or("").to_string()))
        .collect();
    let mut live = seen(&first);
    for batch in [&got, &now, &back, &last] {
        live.extend(seen(batch));
    }
    assert_eq!(replayed, live, "{}", replay.stdout);
}

#[test]
fn reload_says_what_changed_once_and_a_policy_that_does_not_load_once() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &awareness());
    // The first look records what it found: nothing to compare with yet.
    let r = sb.json(&argv![cmd::POLICY, "reload", "--json"], &sb.main);
    assert_eq!((r["changed"].as_bool(), r["profile"].as_str()), (Some(false), Some("awareness")), "{r:#}");
    write_local_policy(&sb, &json!({ "profile": "awareness", "isolation": "snapshot", "automation": { "landing": "on-turn" } }));
    let r = sb.json(&argv![cmd::POLICY, "reload", "--json"], &sb.main);
    assert_eq!(r["changed"], true, "{r:#}");
    assert_eq!(strings(&r["atOnce"]), ["automation.landing"], "{r:#}");
    assert_eq!(strings(&r["newWork"]), ["isolation", "landing.reads"], "{r:#}");
    assert_eq!((r["before"]["isolation"].as_str(), r["after"]["isolation"].as_str()), (Some("serializable"), Some("snapshot")), "{r:#}");
    let text = sb.mascc(&argv![cmd::POLICY, "reload"], &sb.main);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.contains("nothing to apply"), "told once: {}", text.stdout);

    // A file that doesn't load: exit 1, told once as an event; fixed, told again.
    write_local_policy_text(&sb, "{ not json");
    for _ in 0..2 {
        let bad = sb.mascc(&argv![cmd::POLICY, "reload"], &sb.main);
        assert_eq!(bad.code, 1, "{}{}", bad.stdout, bad.stderr);
    }
    write_local_policy(&sb, &json!({ "profile": "awareness", "isolation": "snapshot", "automation": { "landing": "on-turn" } }));
    let ok = sb.json(&argv![cmd::POLICY, "reload", "--json"], &sb.main);
    assert_eq!(ok["changed"], true, "{ok:#}");
    let evs = sb.mascc(&argv![cmd::EVENTS, "--kinds", "policy"], &sb.main);
    let evs: Vec<Value> = evs.stdout.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(evs.len(), 3, "the change, the error once, loading again: {evs:#?}");
    assert!(evs[1]["error"].as_str().is_some() && evs[2]["error"].is_null(), "{evs:#?}");
}

/// Delivery levels apply at once, to warnings already queued too: what the isolation profile kept silent comes at the
/// agent's next step after the switch to awareness.
#[test]
fn a_warning_kept_silent_under_isolation_comes_at_the_next_step_after_the_switch() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &isolation());
    let _s = Server::start(&sb, &["--tick", "20"]);
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a")).env(env::OWNER, "alice");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::OWNER, "bob");
    alice.read("src/app.py");
    bob.edit("src/app.py", "return a\n", "return a + 2\n");
    assert!(warning_items(&alice.read("README.md").context).is_empty(), "silent under isolation");
    write_local_policy(&sb, &awareness());
    let items = warning_items(&alice.read("README.md").context);
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(items[0].contains("src/app.py") && items[0].ends_with("[stale_read]"), "{items:?}");
}
