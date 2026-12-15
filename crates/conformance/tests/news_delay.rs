//! Conformance: the test-only news delay (`MASCC_TEST_NEWS_DELAY_MS`, spec/hooks.md §7). What an agent learns about
//! other works (a peer's write, a peer's landing and the sync after it, a look at a peer's uncommitted changes) reaches it
//! only once that activity is at least the delay old. Its own activity is never held, and the landing check is not
//! delayed. Unset or 0: no change. Times are set per event with `MASCC_NOW`, never slept.

use mascc_conformance::scenario::{commit_all, is_ancestor, land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use serde_json::Value;

const T0: i64 = 1_800_000_000_000;
const DELAY: i64 = 10_000;

fn at(sb: &Sandbox, t: i64) {
    sb.set_env(env::NOW, t.to_string());
}

fn sandbox(delay: Option<&str>) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    if let Some(d) = delay {
        sb.set_env(env::TEST_NEWS_DELAY_MS, d);
    }
    at(&sb, T0);
    sb
}

/// Alice reads area; bob then changes it in his uncommitted work (a stale read for alice, queued at bob's write).
fn bob_changes_what_alice_read<'a>(sb: &'a Sandbox) -> (ClaudeAgent<'a>, ClaudeAgent<'a>) {
    let alice = ClaudeAgent::new(sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    at(sb, T0 + 1_000);
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    (alice, bob)
}

fn about_area(context: &str) -> bool {
    warning_items(context).iter().any(|i| i.contains("pkg/geo.py"))
}

#[test]
fn a_warning_about_a_peers_write_is_held_until_the_write_is_the_delay_old_then_delivered_once() {
    let sb = sandbox(Some(&DELAY.to_string()));
    let (alice, _bob) = bob_changes_what_alice_read(&sb);
    at(&sb, T0 + 2_000);
    let early = alice.read("README.md");
    assert!(!about_area(&early.context), "delivered before the delay: {}", early.context);
    // Bob's write is at T0 + 1 s: one ms short of the delay, still held.
    at(&sb, T0 + 1_000 + DELAY - 1);
    let still = alice.read("README.md");
    assert!(!about_area(&still.context), "delivered before the delay: {}", still.context);
    let queued = sb.sql("SELECT COUNT(*) AS n FROM notification WHERE recipient_session = 'cc-alice' AND delivered_at IS NULL", &[]);
    assert!(queued[0]["n"].as_i64().unwrap_or(0) >= 1, "the warning waits in the queue");
    at(&sb, T0 + 1_000 + DELAY);
    let late = alice.read("README.md");
    assert!(about_area(&late.context), "delivered once the write is the delay old: {}", late.context);
    at(&sb, T0 + 1_000 + DELAY + 5_000);
    let again = alice.read("README.md");
    assert!(!about_area(&again.context), "delivered once: {}", again.context);
    assert_eq!(sb.errors_log(), None);
}

#[test]
fn the_age_is_the_peers_write_not_the_warning_a_read_of_long_changed_code_is_warned_at_once() {
    let sb = sandbox(Some(&DELAY.to_string()));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("README.md");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    // Alice reads area after bob's write is older than the delay: the warning queued by her read is old news.
    at(&sb, T0 + DELAY + 1_000);
    let read = alice.read("pkg/geo.py");
    assert!(about_area(&read.context), "{}", read.context);
    // A fresh write by bob, read by alice a second later: held for the delay from bob's write.
    at(&sb, T0 + 30_000);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    at(&sb, T0 + 31_000);
    let r2 = alice.read("pkg/report.py");
    assert!(!warning_items(&r2.context).iter().any(|i| i.contains("pkg/report.py")), "{}", r2.context);
    at(&sb, T0 + 30_000 + DELAY);
    let r3 = alice.read("README.md");
    assert!(warning_items(&r3.context).iter().any(|i| i.contains("pkg/report.py")), "{}", r3.context);
}

fn delivered_at_next_call(delay: Option<&str>) -> String {
    let sb = sandbox(delay);
    let (alice, _bob) = bob_changes_what_alice_read(&sb);
    at(&sb, T0 + 2_000);
    alice.read("README.md").context
}

#[test]
fn unset_or_0_the_warning_comes_at_the_next_call_as_without_the_setting() {
    let none = delivered_at_next_call(None);
    assert!(about_area(&none), "{none}");
    for d in ["0", "", "ten"] {
        let ctx = delivered_at_next_call(Some(d));
        assert_eq!(ctx, none, "MASCC_TEST_NEWS_DELAY_MS={d:?} changes nothing");
    }
}

/// Alice reads area and calls it in uncommitted work; bob changes area, updates the caller on main, and lands at T0 + 1 s.
fn bob_lands<'a>(sb: &'a Sandbox) -> ClaudeAgent<'a> {
    let alice = ClaudeAgent::new(sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    at(sb, T0 + 1_000);
    assert_eq!(land(sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    alice
}

#[test]
fn a_peers_landing_is_not_announced_or_synced_before_the_delay_then_it_is() {
    let sb = sandbox(Some(&DELAY.to_string()));
    let alice = bob_lands(&sb);
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    at(&sb, T0 + 5_000);
    let early = alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "not synced before the delay: {}", early.context);
    assert!(warning_items(&early.context).is_empty(), "nothing about the landing before the delay: {}", early.context);
    at(&sb, T0 + 1_000 + DELAY);
    let late = alice.read("README.md");
    assert!(is_ancestor(sb.wt("a"), "main", "HEAD"), "synced once the landing is the delay old: {}", late.context);
    assert!(warning_items(&late.context).iter().any(|i| i.contains("merged main")), "{}", late.context);
    assert_eq!(sb.errors_log(), None);
}

#[test]
fn without_the_delay_the_same_landing_is_synced_at_the_next_call() {
    let sb = sandbox(Some("0"));
    let alice = bob_lands(&sb);
    at(&sb, T0 + 5_000);
    let next = alice.read("README.md");
    assert!(is_ancestor(sb.wt("a"), "main", "HEAD"), "{}", next.context);
}

/// The landing check's answer for alice's work, after bob's signature change landed at T0 + 1 s: alice lands at T0 + 2 s.
fn alice_lands_inside_the_window(delay: Option<&str>) -> (Value, String, String) {
    let sb = sandbox(delay);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(sb.wt("a"), "alice: double");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    at(&sb, T0 + 1_000);
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    let main = git(&sb.main, &["rev-parse", "main"]);
    at(&sb, T0 + 2_000);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED), "{}", to_json(&res.raw));
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main, "a rejected landing leaves main as it was");
    let kinds: Vec<Value> = res.blocking.iter().map(|f| serde_json::json!([f["kind"], f["severity"], f["path"]])).collect();
    // Alice's own landing's answer is not news: it reaches her at her next call, inside the window.
    at(&sb, T0 + 3_000);
    let next = alice.read("README.md");
    (Value::Array(kinds), res.result, next.context)
}

#[test]
fn the_landing_check_still_rejects_inside_the_delay_window_exactly_as_without_the_setting() {
    let (without, r0, told0) = alice_lands_inside_the_window(None);
    let (with, r1, told1) = alice_lands_inside_the_window(Some("60000"));
    assert_eq!((&with, &r1), (&without, &r0), "the landing check is the same with the delay");
    // Without the delay, alice also hears of bob's write and landing, and main is merged into her workspace. With it,
    // that news is held; her own landing's answer is not.
    let answer = |ctx: &str| warning_items(ctx).into_iter().filter(|i| i.ends_with(&format!("[{}]", finding::READ_VERSION_MISMATCH))).collect::<Vec<_>>();
    assert_eq!(answer(&told0).len(), 1, "{told0}");
    assert!(warning_items(&told0).len() > 1, "{told0}");
    assert_eq!(warning_items(&told1), answer(&told0), "the rejection reaches alice at once, and nothing else does: {told1}");
}

#[test]
fn a_look_at_a_peers_uncommitted_code_does_not_see_a_change_younger_than_the_delay() {
    let sb = sandbox(Some(&DELAY.to_string()));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("README.md");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    let look = |t: i64| {
        at(&sb, t);
        sb.mascc(&argv![cmd::PEEK, "--name-only", "pkg/geo.py"], sb.wt("a"))
    };
    let early = look(T0 + 1_000);
    assert!(early.stdout.contains("No other work is changing pkg/geo.py"), "bob's change is not seen before the delay: {}", early.stdout);
    let late = look(T0 + DELAY);
    assert!(late.stdout.contains("pkg/geo.py"), "seen once it is the delay old: {}{}", late.stdout, late.stderr);
}
