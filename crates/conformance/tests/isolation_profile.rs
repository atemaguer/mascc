//! Conformance: the isolation profile. Work that no hook saw (a harness that commits by itself and
//! calls `mascc land` or the SDK's commit) is known by its branch and base: the landing judges it from its diff
//! (overlapping edits, outgoing and incoming breaks by parsed code and by names, conflict markers, landing.checks),
//! skips stale reads and says so once.

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::{commit_all, is_ancestor, land, AREA_SIG, FILES, GEO, NO_ARGS, REPORT};
use mascc_conformance::*;
use serde_json::{json, Value};

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn kinds(blocking: &[Value]) -> Vec<String> {
    blocking.iter().map(|f| f["kind"].as_str().unwrap_or_default().to_string()).collect()
}

/// Write a file in a workspace and commit everything with plain git: no hook sees it.
fn write_commit(sb: &Sandbox, ws: &str, rel: &str, content: &str, message: &str) -> String {
    sb.write_file(sb.wt(ws), rel, content);
    commit_all(sb.wt(ws), message)
}

#[test]
fn work_no_hook_saw_lands_from_its_diff_and_says_once_that_stale_reads_were_not_checked() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let tip = write_commit(&sb, "a", "pkg/report.py", &REPORT.replace("\"area \"", "\"area: \""), "alice: colon");
    assert!(sb.sql("SELECT id FROM txn", &[]).is_empty(), "no hook ran: no work recorded yet");

    let dry = land(&sb, sb.wt("a"), &["--dry-run"]);
    assert_eq!(dry.result, land::WOULD_LAND, "{}", pretty(&dry.raw));
    assert_eq!(dry.raw["results"][0]["readsRecorded"], json!(false), "{}", pretty(&dry.raw));
    let text = sb.mascc(&argv![cmd::LAND, "--dry-run"], sb.wt("a"));
    assert_eq!(text.stdout.matches("stale reads not checked").count(), 1, "said once: {}", text.stdout);

    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
    assert!(is_ancestor(&sb.main, &tip, "main"));
    assert!(res.raw["results"][0]["blocking"].as_array().is_some_and(|b| b.is_empty()));
    let txns = sb.sql("SELECT status, base_commit FROM txn", &[]);
    assert_eq!(txns.len(), 1, "one work, opened for the landing: {txns:?}");
    assert_eq!(txns[0]["status"], json!("committed"));
}

#[test]
fn overlapping_edits_without_hooks_are_rejected() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_commit(&sb, "a", "pkg/report.py", &REPORT.replace("\"area \"", "\"area: \""), "alice");
    write_commit(&sb, "b", "pkg/report.py", &REPORT.replace("\"area \"", "\"Area \""), "bob");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    let res = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert!(kinds(&res.blocking).iter().any(|k| k == finding::WW), "{}", pretty(&res.raw));
}

#[test]
fn an_outgoing_break_by_parsed_code_without_hooks_is_rejected() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    // bob changes area's signature and leaves report.py's call as it was.
    write_commit(&sb, "b", "pkg/geo.py", &GEO.replace(AREA_SIG.0, AREA_SIG.1), "bob: unit");
    let res = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert!(kinds(&res.blocking).iter().any(|k| k == finding::WRITE_SKEW), "{}", pretty(&res.raw));
}

#[test]
fn an_incoming_break_by_parsed_code_without_hooks_is_rejected() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    // alice adds a caller of area(w, h); bob changes the signature and its callers, and lands first.
    let report = REPORT.replace("def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    write_commit(&sb, "a", "pkg/report.py", &report, "alice: double");
    sb.write_file(sb.wt("b"), "pkg/geo.py", &GEO.replace(AREA_SIG.0, AREA_SIG.1));
    write_commit(&sb, "b", "pkg/report.py", &REPORT.replace("str(geo.area(w, h))", "str(geo.area(w, h, 1))"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert!(res.blocking.iter().any(|f| f["message"].as_str().unwrap_or("").contains("area")), "{}", pretty(&res.raw));
}

#[test]
fn a_heading_another_work_links_to_without_hooks_is_an_incoming_break_by_names() {
    let files = [("docs/guide.md", "# Guide\n\n## Install steps\n\nRun it.\n"), ("README.md", "# demo\n")];
    let sb = Sandbox::with(RepoOptions::new().files(&files));
    // alice links to the heading; bob renames it and lands first.
    write_commit(&sb, "a", "README.md", "# demo\n\nSee [the install steps](docs/guide.md#install-steps).\n", "alice: link");
    write_commit(&sb, "b", "docs/guide.md", "# Guide\n\n## Setup\n\nRun it.\n", "bob: rename");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
}

#[test]
fn prepare_and_check_judge_work_no_hook_saw_and_after_an_outside_merge_new_commits_are_new_work() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_commit(&sb, "a", "pkg/report.py", &REPORT.replace("\"area \"", "\"area: \""), "alice: colon");
    let prep = sb.json_codes(&argv![cmd::DONE, "--json"], sb.wt("a"), &[0]);
    assert_eq!(prep["prepared"], json!(true), "{}", pretty(&prep));
    assert_eq!(prep["readsRecorded"], json!(false), "{}", pretty(&prep));

    // The harness merges with git, outside mascc (as some harnesses do): mascc infers that the work landed.
    git(&sb.main, &["merge", "-q", "--no-ff", "-m", "Merge alice changes", "a"]);
    let check = sb.json_codes(&argv![cmd::CHECK], sb.wt("a"), &[0, 1]);
    assert!(findings_of(&check).is_empty(), "{}", pretty(&check));
    let none = sb.mascc(cmd::DONE, sb.wt("a"));
    assert_eq!(none.code, 2, "nothing new to judge: {}{}", none.stdout, none.stderr);

    // The next turn's commits are new work, known by the branch and its base.
    git(sb.wt("a"), &["merge", "-q", "main"]);
    write_commit(&sb, "a", "README.md", "# demo\n\nmore\n", "alice: readme");
    let prep = sb.json_codes(&argv![cmd::DONE, "--json"], sb.wt("a"), &[0]);
    assert_eq!(prep["prepared"], json!(true), "{}", pretty(&prep));
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
}

// ---- conflict markers

/// CLAUDE.md as a harness's recovery turn committed it: an add/add conflict on the per-user port, unresolved.
const CLAUDE_MD_WITH_MARKERS: &str = "# Project\n\n<<<<<<< HEAD\nA dev server is managed automatically for your workspace on port 3002.\n=======\nA dev server is managed automatically for your workspace on port 3001.\n>>>>>>> b1e11db (Auto-commit by alice)\n";

#[test]
fn the_landing_rejects_conflict_markers_in_the_files_it_changes_with_file_and_line() {
    let files = [("src/catalog.js", "export const items = [];\n"), ("README.md", "# demo\n")];
    let sb = Sandbox::with(RepoOptions::new().files(&files));
    // alice's recovered work: her catalog item, and CLAUDE.md and AGENTS.md with the markers (setup-files).
    sb.write_file(sb.wt("a"), "src/catalog.js", "export const items = [\"mug\"];\n");
    sb.write_file(sb.wt("a"), "AGENTS.md", &CLAUDE_MD_WITH_MARKERS.replace("# Project", "# Agents"));
    write_commit(&sb, "a", "CLAUDE.md", CLAUDE_MD_WITH_MARKERS, "Auto-commit by alice");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    let reason = res.reason.clone().unwrap_or_default();
    assert!(reason.contains("conflict markers") && reason.contains("AGENTS.md:3") && reason.contains("CLAUDE.md:3"), "{reason}");
    let check = &res.raw["results"][0]["checks"][0];
    assert_eq!((check["source"].as_str(), check["ok"].as_bool()), (Some("markers"), Some(false)), "{}", pretty(&res.raw));
    assert!(check["output"].as_str().unwrap_or("").contains("CLAUDE.md:3: <<<<<<< HEAD"), "{}", pretty(check));
    let summary = res.raw["results"][0]["summary"].as_str().unwrap_or_default();
    assert!(summary.starts_with("The changes were not landed in main: they contain conflict markers (") && summary.contains(".md:3"), "{summary}");
    assert!(git(&sb.main, &["ls-tree", "main", "CLAUDE.md"]).is_empty(), "nothing landed");

    // A text landing names the file and line too.
    let text = sb.mascc(cmd::LAND, sb.wt("a"));
    assert!(text.stdout.contains("CLAUDE.md:3: <<<<<<< HEAD"), "{}", text.stdout);

    // Resolved: it lands, and a landing without markers shows no marker check.
    sb.write_file(sb.wt("a"), "AGENTS.md", "# Agents\n");
    write_commit(&sb, "a", "CLAUDE.md", "# Project\n", "alice: resolve");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
    assert_eq!(res.raw["results"][0]["checks"], json!([]), "{}", pretty(&res.raw));
}

#[test]
fn conflict_markers_off_or_exempt_files_land_and_lookalikes_never_count() {
    let files = [("README.md", "# demo\n")];
    let policy = json!({ "version": 1, "landing": { "conflict_markers": { "exempt": ["docs/git/**"] } } });
    let sb = Sandbox::with(RepoOptions::new().files(&files).policy(policy));
    // A doc that shows markers on purpose, and a Markdown heading underlined with =======.
    sb.write_file(sb.wt("a"), "docs/git/conflicts.md", CLAUDE_MD_WITH_MARKERS);
    write_commit(&sb, "a", "docs/notes.md", "Title\n=======\n\n> <<<<<<< HEAD is how git starts a conflict\n", "docs");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));

    // Off: markers anywhere land (the project's own checks decide).
    let sb = Sandbox::with(RepoOptions::new().files(&files).policy(json!({ "version": 1, "landing": { "conflict_markers": false } })));
    write_commit(&sb, "a", "CLAUDE.md", CLAUDE_MD_WITH_MARKERS, "markers");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);

    // A wrong value is a policy error that names the key.
    let bad = Sandbox::with(RepoOptions::new().files(&files));
    write_local_policy(&bad, &json!({ "landing": { "conflict_markers": "yes" } }));
    let r = bad.mascc(&argv![cmd::POLICY, "show"], bad.wt("a"));
    assert_ne!(r.code, 0);
    assert!(r.stderr.contains("landing.conflict_markers"), "{}", r.stderr);
}

// ---- one workspace per user: an owner the harness names

const APP: &str = "RATE = 3\n\n\ndef price(a):\n    return a * RATE\n";

#[test]
fn two_chats_of_one_owner_in_one_workspace_are_one_party() {
    let files = [("src/app.py", APP), ("README.md", "# demo\n")];
    let sb = Sandbox::with(RepoOptions::new().files(&files));
    let chat1 = ClaudeAgent::new(&sb, "chat-1", sb.wt("a")).env(env::OWNER, "alice");
    let chat2 = ClaudeAgent::new(&sb, "chat-2", sb.wt("a")).env(env::OWNER, "alice");
    chat1.start();
    chat1.read("src/app.py");
    assert_eq!(chat2.start().context, "", "no note about another agent in this checkout");
    chat1.edit("src/app.py", "RATE = 3", "RATE = 4");
    let b = chat2.edit("src/app.py", "return a * RATE", "return a * RATE + 1");
    let said = format!("{}{}", b.pre.context, b.post.as_ref().map(|p| p.context.clone()).unwrap_or_default());
    assert!(!said.contains("same checkout"), "{said}");
    assert!(!chat1.read("README.md").pre.context.contains("same checkout"));
    // One open work, and no isolation finding between them.
    let txns = sb.sql("SELECT id FROM txn WHERE status = 'open'", &[]);
    assert_eq!(txns.len(), 1, "{txns:?}");
    let findings = findings_of(&sb.json_codes(&argv![cmd::CHECK], sb.wt("a"), &[0, 1]));
    assert!(findings.iter().all(|f| f["kind"] != "isolation_violation"), "{}", pretty(&json!(findings)));

    // Another owner in the same checkout is another party, as before.
    let bob = ClaudeAgent::new(&sb, "bob-chat", sb.wt("a")).env(env::OWNER, "bob");
    assert!(bob.start().context.contains("same checkout"), "a different owner is another agent");
}

#[test]
fn warnings_name_the_owner_as_the_person() {
    let files = [("src/app.py", APP), ("src/shop.py", "from src.app import price\n\n\ndef total(a):\n    return price(a)\n"), ("README.md", "# demo\n")];
    let sb = Sandbox::with(RepoOptions::new().files(&files));
    let alice = ClaudeAgent::new(&sb, "alice-chat", sb.wt("a")).env(env::OWNER, "alice");
    let bob = ClaudeAgent::new(&sb, "bob-chat", sb.wt("b")).env(env::OWNER, "bob");
    alice.read("src/app.py");
    alice.edit("src/shop.py", "return price(a)", "return price(a) + 1");
    bob.read("src/app.py");
    bob.edit("src/app.py", "def price(a):", "def price(a, tax):");
    let next = alice.read("README.md").pre.context;
    assert!(next.contains("bob"), "{next}");
    assert!(next.contains("user bob"), "the envelope names the person: {next}");
    let ws = sb.sql("SELECT user FROM workspace WHERE user IS NOT NULL ORDER BY user", &[]);
    assert_eq!(ws, vec![json!({"user": "alice"}), json!({"user": "bob"})]);
}

// ---- the sync digest (signals.sync_digest)

/// Every finding rule and notice but the sync's silent: live warnings say nothing.
fn silent_but_sync() -> Value {
    let kinds = ["ww", "stale_read", "dirty_read", "write_skew", "read_version_mismatch", "phantom", "isolation_violation", "opaque", "checkpoint", "subscription", "branch"];
    Value::Object(kinds.iter().map(|k| (k.to_string(), json!("silent"))).collect())
}

#[test]
fn the_sync_brings_one_digest_in_the_envelope_form_even_when_live_warnings_are_silent() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let mut d = silent_but_sync();
    d["refresh"] = json!("silent"); // even so: the digest is delivered
    write_local_policy(&sb, &json!({ "signals": { "delivery": d, "sync_digest": true } }));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).env(env::OWNER, "alice");
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).env(env::OWNER, "bob");
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    let b = bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    assert!(warning_items(&b.post.as_ref().map(|p| p.context.clone()).unwrap_or_default()).is_empty(), "live warnings are silent");
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);

    let next = alice.read("README.md");
    let items = warning_items(&next.context);
    assert_eq!(items.len(), 1, "one digest: {}", next.context);
    let digest = &items[0];
    assert!(digest.contains("merged main"), "{digest}");
    assert!(digest.contains("pkg/report.py"), "what concerns her work: {digest}");
    assert!(next.context.contains("bob (user bob, workspace wt-b, branch b)") && next.context.contains("last commit \"bob: unit\""), "the envelope: {}", next.context);
    assert!(warning_items(&alice.read("README.md").context).is_empty(), "said once");
}

#[test]
fn without_the_sync_digest_the_sync_notice_is_as_before() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    commit_all(sb.wt("b"), "bob: unit");
    let _ = land(&sb, sb.wt("b"), &["--force"]);
    let next = alice.read("README.md").context;
    assert!(next.contains("merged main") && !next.contains("last commit \"bob: unit\""), "{next}");
}

// ---- the profile key

#[test]
fn the_isolation_profile_presets_its_keys_and_keys_set_explicitly_win() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).policy(json!({ "version": 1, "profile": "isolation", "automation": { "landing": "on-turn" } })));
    let p = sb.json(&argv![cmd::POLICY, "show"], sb.wt("a"));
    assert_eq!(p["profile"], "isolation");
    assert_eq!((p["warn"]["enabled"].clone(), p["signals"]["sync_digest"].clone()), (json!(true), json!(true)));
    assert_eq!(p["signals"]["arrival"], json!(false), "no arrival notes: works meet at the sync and the landing");
    assert_eq!(p["automation"]["lander"], "harness");
    assert_eq!(p["automation"]["landing"], "on-turn", "left to the project");
    assert_eq!(p["landing"]["conflict_markers"]["check"], true);
    let d = &p["signals"]["delivery"];
    assert_eq!((d["refresh"].as_str(), d["landing"].as_str()), (Some("tier"), Some("tier")), "heard, by their tiers: {d}");
    assert!(["ww", "stale_read", "write_skew", "checkpoint", "isolation_violation"].iter().all(|k| d[k] == "silent"), "{d}");
    let from: Vec<&str> = p["from_profile"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(from.contains(&"automation.lander") && from.contains(&"signals.delivery.ww") && !from.contains(&"automation.landing"), "{from:?}");

    // The local policy sets two of the keys itself: they win, and are not "from the profile".
    write_local_policy(&sb, &json!({ "automation": { "lander": "agent" }, "signals": { "delivery": { "ww": "interrupt" } } }));
    let p = sb.json(&argv![cmd::POLICY, "show"], sb.wt("a"));
    assert_eq!(p["automation"]["lander"], "agent");
    assert_eq!(p["signals"]["delivery"]["ww"], "interrupt");
    assert_eq!(p["signals"]["delivery"]["stale_read"], "silent");
    let from: Vec<&str> = p["from_profile"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(!from.contains(&"automation.lander") && !from.contains(&"signals.delivery.ww") && from.contains(&"signals.delivery.stale_read"), "{from:?}");
    let text = sb.mascc(&argv![cmd::POLICY, "show"], sb.wt("a")).stdout;
    assert!(text.contains("profile:        isolation (sets "), "{text}");
    assert!(text.contains("lander:         agent"), "{text}");

    // A later layer back to awareness: today's defaults, nothing from a profile.
    write_local_policy(&sb, &json!({ "profile": "awareness" }));
    let p = sb.json(&argv![cmd::POLICY, "show"], sb.wt("a"));
    assert_eq!((p["profile"].as_str(), p["automation"]["lander"].as_str(), p["signals"]["sync_digest"].as_bool()), (Some("awareness"), Some("agent"), Some(false)));
    assert_eq!(p["signals"]["delivery"]["ww"], "tier");
    assert_eq!(p["signals"]["arrival"], json!(true));
    assert_eq!(p["from_profile"], json!([]));
    // An unknown profile is a policy error that names the key.
    write_local_policy(&sb, &json!({ "profile": "solo" }));
    let r = sb.mascc(&argv![cmd::POLICY, "show"], sb.wt("a"));
    assert!(r.code != 0 && r.stderr.contains("profile: expected one of awareness, isolation"), "{}", r.stderr);
}

#[test]
fn the_isolation_profile_end_to_end_silent_warnings_one_digest_the_harness_lands_markers_rejected() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({ "profile": "isolation", "automation": { "landing": "manual" } }));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).env(env::OWNER, "alice").env(env::DAEMON, "sync");
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).env(env::OWNER, "bob");
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    let b = bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    assert!(warning_items(&b.post.as_ref().map(|p| p.context.clone()).unwrap_or_default()).is_empty(), "live warnings are silent");
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    // The harness lands bob's work (the merge button).
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    // alice's next step: one digest, which names bob and what of hers uses the old version.
    let next = alice.read("README.md").context;
    let items = warning_items(&next);
    assert_eq!(items.len(), 1, "{next}");
    assert!(next.contains("merged main") && next.contains("bob (user bob") && next.contains("pkg/report.py"), "{next}");
    assert!(!next.contains("mascc land"), "{next}");
    // She adapts; a commit of hers with conflict markers is rejected by the harness's landing.
    alice.edit("pkg/report.py", "return geo.area(w, h) * 2", "return geo.area(w, h, 1) * 2");
    sb.write_file(sb.wt("a"), "NOTES.md", "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> x\n");
    git(sb.wt("a"), &["add", "-A"]);
    git(sb.wt("a"), &["commit", "-qm", "alice: notes"]);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED);
    assert!(res.reason.clone().unwrap_or_default().contains("NOTES.md:1"), "conflict markers: {}", pretty(&res.raw));
}

// A rejection's `reason` is a count ("1 blocking finding …"); `summary` is one sentence about the
// main finding, else the failed check, that a harness can show a person as it is.
#[test]
fn every_landing_result_has_a_one_sentence_summary_of_what_happened_and_why() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let summary = |res: &mascc_conformance::scenario::LandResult| res.raw["results"][0]["summary"].as_str().unwrap_or_default().to_string();
    let one_sentence = |s: &str| !s.is_empty() && s.ends_with('.') && !s.contains('\n');
    // A finding: bob changes area's signature and leaves report.py's call as it was.
    write_commit(&sb, "b", "pkg/geo.py", &GEO.replace(AREA_SIG.0, AREA_SIG.1), "bob: unit");
    let res = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert!(res.reason.as_deref().unwrap_or("").contains("blocking finding"));
    let s = summary(&res);
    assert!(s.starts_with("The changes were not landed in main: pkg/geo.py: ") && s.contains("area") && one_sentence(&s), "{s}");
    assert!(!s.contains("Update that call"), "the first sentence only: {s}");
    // A failed check, on work that is otherwise fine.
    write_local_policy(&sb, &json!({ "landing": { "checks": ["false"] } }));
    write_commit(&sb, "a", "README.md", "# demo, two\n", "alice: readme");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert_eq!(summary(&res), "The changes were not landed in main: `false` failed on the changes merged with main.");
    // A dry run, and a landing.
    write_local_policy(&sb, &json!({}));
    assert_eq!(summary(&land(&sb, sb.wt("a"), &["--dry-run"])), "The changes would land in main.");
    assert_eq!(summary(&land(&sb, sb.wt("a"), NO_ARGS)), "The changes landed in main.");
}

// Work no hook saw is recorded only when it is prepared, after its commits. Its own commits are those made on its branch
// after its base, however long before that (the reflog's time alone, within a second of the record, lost them on a busy
// machine: the outside merge then went unnoticed and `done` prepared the landed work again).
#[test]
fn commits_made_long_before_the_work_is_recorded_are_still_its_own() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_commit(&sb, "a", "pkg/report.py", &REPORT.replace("\"area \"", "\"area: \""), "alice: colon");
    std::thread::sleep(std::time::Duration::from_millis(2500));
    let prep = sb.json_codes(&argv![cmd::DONE, "--json"], sb.wt("a"), &[0]);
    assert_eq!(prep["prepared"], json!(true), "{}", pretty(&prep));
    git(&sb.main, &["merge", "-q", "--no-ff", "-m", "Merge alice changes", "a"]);
    let none = sb.mascc(cmd::DONE, sb.wt("a"));
    assert_eq!(none.code, 2, "the outside merge landed it: nothing new to judge: {}{}", none.stdout, none.stderr);
}
