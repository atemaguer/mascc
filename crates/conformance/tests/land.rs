//! Conformance: the landing check through `land`: a landing that passes, and landings rejected for a
//! stale read, a changed return value (write skew: the second lander breaks a call that landed first) and a signature
//! change.

use mascc_conformance::scenario::{commit_all, is_ancestor, land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

// TS: 'committed work with nothing in the way: --dry-run would land, then it lands, and main moves to the candidate'
#[test]
fn committed_work_with_nothing_in_the_way_dry_run_would_land_then_it_lands_and_main_moves_to_the_candidate() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    let tip = commit_all(sb.wt("a"), "alice: colon");
    let before = git(&sb.main, &["rev-parse", "main"]);

    let dry = land(&sb, sb.wt("a"), &["--dry-run"]);
    assert_eq!((dry.code, dry.result.as_str()), (land::exit::LANDED, land::WOULD_LAND));
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), before, "a dry run changes nothing");

    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str(), res.blocking.clone()), (land::exit::LANDED, land::LANDED, vec![]));
    let after = git(&sb.main, &["rev-parse", "main"]);
    assert_ne!(after, before);
    assert_eq!(res.raw["results"][0]["candidate"], json!(after));
    assert!(is_ancestor(&sb.main, &tip, "main"), "the work is on main");
    assert_eq!(git(&sb.main, &["show", "main:pkg/report.py"]), git(sb.wt("a"), &["show", "HEAD:pkg/report.py"]));
    let txn = sb.sql("SELECT status FROM txn_workspace WHERE locator = ? ORDER BY id DESC LIMIT 1", &[json!(sb.wt("a").s())]);
    assert_ne!(txn.first().map(|t| t["status"].clone()), Some(json!("open")), "the work is no longer open");
}

// TS: 'wrong usage and setup errors exit 2: an unknown option, no open work, an unknown --txn'
#[test]
fn wrong_usage_and_setup_errors_exit_2_an_unknown_option_no_open_work_an_unknown_txn() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let bogus = sb.mascc(&argv![cmd::LAND, "--bogus"], sb.wt("a"));
    assert_eq!(bogus.code, 2);
    assert!(re(r"^mascc land: Unknown option '--bogus'").is_match(&bogus.stderr), "{}", bogus.stderr);
    assert!(bogus.stderr.contains("usage: mascc land"), "{}", bogus.stderr);
    let none = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(none.code, 2);
    assert!(re(r"(?m)^mascc land: no open work in this workspace$").is_match(&none.stderr), "{}", none.stderr);
    let unknown = sb.mascc(&argv![cmd::LAND, "--txn", "999"], sb.wt("a"));
    assert_eq!(unknown.code, 2);
    assert!(re(r"(?m)^mascc land: no work with id 999$").is_match(&unknown.stderr), "{}", unknown.stderr);
}

// TS: 'rejected for a stale read: a call written against the signature read, after the signature changed on main'
#[test]
fn rejected_for_a_stale_read_a_call_written_against_the_signature_read_after_the_signature_changed_on_main() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(sb.wt("a"), "alice: double");
    // Bob changes area and updates the caller he can see.
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    let main = git(&sb.main, &["rev-parse", "main"]);

    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED), "{}", pretty(&res.raw));
    assert!(!res.blocking.is_empty());
    let blocking = to_json(&json!(res.blocking));
    assert!(res.blocking.iter().all(|f| VERSION_FINDINGS.contains(&f["kind"].as_str().unwrap_or(""))), "{blocking}");
    let report = re(r"pkg/report\.py");
    assert!(
        res.blocking.iter().any(|f| {
            let msg = f["message"].as_str().unwrap_or("");
            let path = match &f["path"] {
                Value::String(s) => s.clone(),
                Value::Null => "undefined".into(),
                o => o.to_string(),
            };
            f["severity"] == "high" && msg.contains("area") && report.is_match(&format!("{path} {msg}"))
        }),
        "{blocking}"
    );
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main, "a rejected landing leaves main as it was");

    // The rejection reaches alice at her next tool call.
    let next = alice.read("README.md");
    assert!(warning_items(&next.context).iter().any(|i| i.contains("area") || i.contains("land")), "{}", next.context);
}

// TS: 'rejected for a signature change that breaks a call already on main (pkg/report.py)'
#[test]
fn rejected_for_a_signature_change_that_breaks_a_call_already_on_main() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    commit_all(sb.wt("b"), "bob: unit");
    let res = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED));
    let f = res.blocking.first().cloned().unwrap_or(Value::Null);
    assert!(CALLER_FINDINGS.contains(&f["kind"].as_str().unwrap_or("")), "{}", to_json(&json!(res.blocking)));
    assert_eq!(f["kind"], finding::WRITE_SKEW);
    let msg = f["message"].as_str().unwrap_or("");
    assert!(re(r"pkg/report\.py:\d+").is_match(msg), "{msg}");
    assert!(msg.contains("unit"), "{msg}");
    let text = sb.mascc(cmd::LAND, sb.wt("b"));
    assert_eq!(text.code, land::exit::REJECTED);
    assert!(text.stdout.contains("REJECTED"), "{}", text.stdout);
}

// TS: 'rejected for write skew from a return change: a call of price landed first, unseen by the work that changes what price returns'
#[test]
fn rejected_for_write_skew_from_a_return_change_a_call_of_price_landed_first_unseen_by_the_work_that_changes_what_price_returns() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/shop.py");
    alice.edit("pkg/shop.py", "    return \"item\"\n", "    return \"item\"\n\n\ndef total(x):\n    return price.price(x) * 2 + 1\n");
    commit_all(sb.wt("a"), "alice: total");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);

    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    bob.read("pkg/price.py");
    bob.edit("pkg/price.py", "return x + 5", "return (x + 5, \"EUR\")");
    commit_all(sb.wt("b"), "bob: price with currency");
    let res = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED), "{}", pretty(&res.raw));
    let f = res.blocking.first().cloned().unwrap_or(Value::Null);
    assert!(CALLER_FINDINGS.contains(&f["kind"].as_str().unwrap_or("")), "{}", to_json(&json!(res.blocking)));
    let msg = f["message"].as_str().unwrap_or("");
    assert!(msg.contains("price"), "{msg}");
    assert!(re(r"pkg/shop\.py:\d+").is_match(msg), "{msg}");
}

// TS: 'rejected for overlapping writes: the second lander changed the lines the first one landed'
#[test]
fn rejected_for_overlapping_writes_the_second_lander_changed_the_lines_the_first_one_landed() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).edit("pkg/geo.py", "    return w * h\n", "    return w * h * 1.0\n");
    ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).edit("pkg/geo.py", "    return w * h\n", "    return abs(w * h)\n");
    commit_all(sb.wt("a"), "alice: float");
    commit_all(sb.wt("b"), "bob: abs");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    let res = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED), "{}", pretty(&res.raw));
    let conflict = Regex::new(r"(?i)conflict").unwrap();
    assert!(
        res.blocking.iter().any(|f| f["kind"] == finding::WW && f["path"] == "pkg/geo.py")
            || conflict.is_match(res.reason.as_deref().unwrap_or("")),
        "{}",
        to_json(&res.raw["results"][0])
    );
}

/// Alice's committed edit in workspace a, ready to land.
fn alice_colon(sb: &Sandbox) {
    let alice = ClaudeAgent::new(sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    commit_all(sb.wt("a"), "alice: colon");
}

#[test]
fn a_git_lock_held_while_the_target_moves_is_waited_for_briefly_then_named() {
    // Another git process holding the main checkout's index.lock while the landing fast-forwards main there: the
    // update is tried again for up to 2 s, then the work is rejected with the lock named, and main has not moved.
    if kinds::skip_with_clones("the lock is the main checkout's: once the repository has clones, the target is the shared remote's branch, which the main checkout only follows") {
        return;
    }
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    alice_colon(&sb);
    let before = git(&sb.main, &["rev-parse", "main"]);
    let lock = sb.main.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    let t0 = std::time::Instant::now();
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    let took = t0.elapsed();
    std::fs::remove_file(&lock).unwrap();
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED), "{}", pretty(&res.raw));
    let reason = res.reason.clone().unwrap_or_default();
    assert!(reason.contains("another git process holds") && reason.contains(".git/index.lock") && reason.contains("2 s"), "{reason}");
    assert!(took >= std::time::Duration::from_secs(2), "it waited for the lock: {took:?}");
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), before);
    // With the lock gone, it lands.
    let again = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((again.code, again.result.as_str()), (land::exit::LANDED, land::LANDED), "{}", pretty(&again.raw));
}
