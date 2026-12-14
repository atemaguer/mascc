//! The landing check on code in a language without a parser (Rust, Go, Java, …; spec/findings.md
//! "Stale reads of other text files"): such a file is judged by its names, and a name counts as removed or renamed only
//! when the target's version of the file no longer has it, and only when the changed file defines it by its shape.
//!
//! The recorded case (mascc's own landing of branch-coord, txn #151, rejected twice): main moved an expression of
//! crates/stig/live/src/refresh.rs into a new helper (`update_of`) and renamed a local variable in one function of
//! notify.rs; the branch's lines name `mascc_stig_lang`, `as_str` and `paths.iter`, which those hunks lost but the files keep
//! (12 and 22 times). The landing said "your change refers to `mascc_stig_lang` …, `as_str` …, which main removed or renamed".

use mascc_conformance::anomaly_kit::land_ok;
use mascc_conformance::scenario::{check, land, NO_ARGS};
use mascc_conformance::*;

const REFRESH: &str = "use mascc_stig_lang::names;\n\npub fn notice(kind: Kind, items: &[Item]) -> String {\n    let paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();\n    let what = mascc_stig_lang::names::update_what(paths.iter().map(|p| p.as_str()));\n    format!(\"{} {what}\", kind.as_str())\n}\n\npub fn targets(paths: &[String]) -> Vec<&str> {\n    paths.iter().map(|p| p.as_str()).collect()\n}\n";
const REFRESH_MAIN: &str = "use mascc_stig_lang::names;\n\npub fn notice(kind: Kind, items: &[Item]) -> String {\n    let named_paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();\n    let what = update_of(&named_paths);\n    format!(\"{} {what}\", kind.as_str())\n}\n\npub fn targets(paths: &[String]) -> Vec<&str> {\n    paths.iter().map(|p| p.as_str()).collect()\n}\n\nfn update_of(paths: &[String]) -> &'static str {\n    mascc_stig_lang::names::update_what(paths.iter().map(|p| p.as_str()))\n}\n";
const BRANCHES: &str = "use mascc_stig_lang::names;\n\npub fn summary(kind: Kind, paths: &[String]) -> String {\n    let n = paths.iter().count();\n    format!(\"{} {n}\", kind.as_str())\n}\n";

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(&[("src/refresh.rs", REFRESH), ("src/lib.rs", "pub mod refresh;\n"), ("README.md", "# demo\n")]).env(env::SYNC, "advise"))
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let feature = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let main = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    feature.start();
    main.start();
    (feature, main)
}

/// Main moves an expression into a helper and renames a local variable of one function, and lands.
fn refactor_and_land(sb: &Sandbox, bob: &ClaudeAgent, file: &str) {
    bob.read("src/refresh.rs");
    bob.write("src/refresh.rs", file);
    bob.commit("refresh: the expression into a helper");
    land_ok(sb, sb.wt("b"), NO_ARGS);
}

fn merge_main(sb: &Sandbox, alice: &ClaudeAgent) {
    alice.bash("git merge --autostash --no-edit main", || {
        git(sb.wt("a"), &["merge", "-q", "--autostash", "--no-edit", "main"]);
        String::new()
    });
}

fn blocking(r: &scenario::LandResult) -> Vec<String> {
    r.blocking.iter().map(|f| format!("{} {} {}", f["kind"].as_str().unwrap_or(""), f["path"].as_str().unwrap_or(""), f["message"].as_str().unwrap_or(""))).collect()
}

#[test]
fn an_expression_moved_into_a_helper_and_a_local_renamed_do_not_remove_the_names_the_file_keeps() {
    for merged in [false, true] {
        let sb = sandbox();
        let (alice, bob) = agents(&sb);
        alice.read("src/refresh.rs");
        if merged {
            // As recorded: the read, then main's change landed and was merged in, then the lines were written.
            refactor_and_land(&sb, &bob, REFRESH_MAIN);
            merge_main(&sb, &alice);
        }
        alice.write("src/branches.rs", BRANCHES);
        alice.commit("branches");
        if !merged {
            refactor_and_land(&sb, &bob, REFRESH_MAIN);
        }
        let f = check(&sb, sb.wt("a"), NO_ARGS);
        assert!(!f.iter().any(|f| f["message"].as_str().unwrap_or("").contains("removed or renamed")), "merged {merged}: {f:?}");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "merged {merged}: {:?}", blocking(&r));
    }
}

// Main drops every `mascc_stig_lang` and `as_str` of the file: still not a use of refresh.rs by the branch, whose lines name
// the crate and the method, not something refresh.rs defines.
#[test]
fn a_word_the_file_only_uses_is_not_a_reference_to_it() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/refresh.rs");
    alice.write("src/branches.rs", BRANCHES);
    alice.commit("branches");
    refactor_and_land(&sb, &bob, &REFRESH_MAIN.replace("mascc_stig_lang", "lang").replace("as_str", "as_ref"));
    let f = check(&sb, sb.wt("a"), NO_ARGS);
    assert!(!f.iter().any(|f| f["message"].as_str().unwrap_or("").contains("removed or renamed")), "{f:?}");
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(r.result, land::LANDED, "{:?}", blocking(&r));
}

// A definition of the file renamed for real: the work still calls the old name. Without a parser for Rust mascc can't
// tell a call from a word, so it says so at warn and the landing goes through; the same in a Markdown or settings file
// blocks (tests/text_landing.rs).
#[test]
fn a_renamed_definition_of_code_without_a_parser_is_reported_at_warn_and_does_not_block() {
    for merged in [false, true] {
        let sb = sandbox();
        let (alice, bob) = agents(&sb);
        alice.read("src/refresh.rs");
        if merged {
            refactor_and_land(&sb, &bob, &REFRESH_MAIN.replace("targets", "target_paths"));
            merge_main(&sb, &alice);
        }
        alice.write("src/branches.rs", "pub fn all(ps: &[String]) -> usize {\n    refresh::targets(ps).len()\n}\n");
        alice.commit("branches");
        if !merged {
            refactor_and_land(&sb, &bob, &REFRESH_MAIN.replace("targets", "target_paths"));
        }
        let f = check(&sb, sb.wt("a"), NO_ARGS);
        let s = f.iter().find(|f| f["kind"] == "stale_read" && f["path"] == "src/refresh.rs").unwrap_or_else(|| panic!("merged {merged}: {f:?}"));
        assert_eq!(s["severity"], "medium", "merged {merged}: {s}");
        let m = s["message"].as_str().unwrap();
        assert!(m.contains("your change refers to `targets` (src/branches.rs:2), which main removed or renamed; mascc has no parser for this language, so it does not block"), "{m}");
        assert_eq!(s["symbols"], serde_json::json!(["targets"]), "{s}");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "merged {merged}: {:?}", blocking(&r));
    }
}

// The outgoing direction: the work renames a function of a Rust file; main added a call of the old name since. A
// heading or key blocks here (tests/text_landing.rs); code without a parser warns.
#[test]
fn a_rename_that_breaks_a_call_main_added_warns_for_code_without_a_parser() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.read("src/refresh.rs");
    bob.write("src/refresh.rs", &REFRESH.replace("targets", "target_paths"));
    bob.commit("rename targets");
    alice.write("src/branches.rs", "pub fn all(ps: &[String]) -> usize {\n    refresh::targets(ps).len()\n}\n");
    alice.commit("branches");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
    let f = check(&sb, sb.wt("b"), NO_ARGS);
    let w = f.iter().find(|f| f["kind"] == "write_skew" && f["direction"] == "outgoing").unwrap_or_else(|| panic!("{f:?}"));
    assert_eq!((w["severity"].as_str(), w["path"].as_str(), w["callers"][0]["path"].as_str()), (Some("medium"), Some("src/refresh.rs"), Some("src/branches.rs")), "{w}");
    assert!(f.iter().all(|f| f["severity"] != "high"), "{f:?}");
    let r = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(r.result, land::LANDED, "{:?}", blocking(&r));
}
