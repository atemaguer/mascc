//! Conformance: `mascc prepare`, two-phase commit's prepare. It validates now; the
//! work is prepared only if nothing blocks, against a recorded base, so `land` can tell whether main moved since; a
//! write after prepare puts the work back to active. (anomalies: prepared work is still open, and abort ends it.)

use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use regex::Regex;
use serde_json::Value;

const FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n"), ("README.md", "# demo\n")];

fn work(sb: &Sandbox, cwd: impl AsRef<std::path::Path>) -> Value {
    sb.json_codes(cmd::CHECK, cwd, &[0, 1])["transactions"][0].clone()
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

// TS: 'passes validation: prepared against the current main; the work stays open; land says main has not moved'
#[test]
fn passes_validation_prepared_against_the_current_main_the_work_stays_open_land_says_main_has_not_moved() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "return a * 2", "return a * 3");
    commit_all(sb.wt("a"), "alice");
    let main = git(&sb.main, &["rev-parse", "main"]);
    let out = sb.mascc(cmd::DONE, sb.wt("a"));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(re(&format!(r"(?m)^txn #\d+ prepared: validated against main@{}", &main[..7])).is_match(&out.stdout), "{}", out.stdout);
    assert_eq!(sb.json(&argv![cmd::DONE, "--json"], sb.wt("a"))["summary"], "The changes are ready to land in main (validated; its checks run when it lands).");
    let t = work(&sb, sb.wt("a"));
    assert_eq!(t["txn"]["status"], "open", "prepare does not end the work");
    assert_eq!((t["prepared"]["target"].clone(), t["prepared"]["base"].clone()), (Value::from("main"), Value::from(main.clone())));
    let text = sb.mascc(cmd::CHECK, sb.wt("a")).stdout;
    assert!(re(r"state {5}prepared against main@").is_match(&text), "{text}");

    let land = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(land.code, land::exit::LANDED, "{}{}", land.stdout, land.stderr);
    assert!(re(r"prepared {4}against main@\w+; main has not moved since").is_match(&land.stdout), "{}", land.stdout);
}

// TS: 'main moves after prepare: land says so and validates again'
#[test]
fn main_moves_after_prepare_land_says_so_and_validates_again() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "return a * 2", "return a * 3");
    commit_all(sb.wt("a"), "alice");
    assert_eq!(sb.mascc(cmd::DONE, sb.wt("a")).code, 0);
    sb.write_file(&sb.main, "README.md", "# moved\n");
    commit_all(&sb.main, "move main");
    let text = sb.mascc(cmd::CHECK, sb.wt("a")).stdout;
    assert!(re(r"prepared against main@\w+ \(main moved since\)").is_match(&text), "{text}");
    let land = sb.json(cmd::LAND, sb.wt("a"));
    assert_eq!(land["results"][0]["result"], land::LANDED);
    assert_eq!(land["results"][0]["prepared"]["moved"], true);
    let help = sb.mascc(&argv![cmd::LAND, "--help"], sb.wt("a")).stdout;
    assert!(re(r"usage: mascc land").is_match(&help), "{help}");
}

// TS: 'a blocking finding: exit 1 with the findings, not prepared'
#[test]
fn a_blocking_finding_exit_1_with_the_findings_not_prepared() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "def foo(a):", "def double(a):");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    commit_all(sb.wt("b"), "bob");
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    let out = sb.mascc(cmd::DONE, sb.wt("a"));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(re(r"not prepared: \d+ blocking findings? against main@").is_match(&out.stdout), "{}", out.stdout);
    assert!(re(r"src/app\.py:1:1 {2}high .*\[ww\]").is_match(&out.stdout), "{}", out.stdout);
    assert!(work(&sb, sb.wt("a")).get("prepared").is_none());
    // The one-sentence summary, as the landing's: the main reason, and how many more.
    let j = sb.json_codes(&argv![cmd::DONE, "--json"], sb.wt("a"), &[1]);
    let summary = j["summary"].as_str().unwrap_or("");
    assert!(re(r"^The changes are not ready to land in main: src/app\.py: [^\n]+\.$").is_match(summary), "{j:#}");
    assert_eq!(j["blocking"].as_array().map(Vec::len).unwrap_or(0) > 1, summary.contains(" more problem"), "{j:#}");
    assert_eq!(sb.mascc(&argv![cmd::DONE, "--txn", "999"], sb.wt("a")).code, 2);
    assert_eq!(sb.mascc(&argv![cmd::DONE, "--bogus"], sb.wt("a")).code, 2);
}

// TS: 'a write after prepare puts the work back to active, with a note to the agent'
#[test]
fn a_write_after_prepare_puts_the_work_back_to_active_with_a_note_to_the_agent() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.edit("src/app.py", "return a * 2", "return a * 3");
    assert_eq!(sb.mascc(cmd::DONE, sb.wt("a")).code, 0);
    let truthy = |v: &Value| !matches!(v, Value::Null | Value::Bool(false));
    assert!(truthy(&work(&sb, sb.wt("a"))["prepared"]));
    // A read changes nothing.
    let ctx = alice.read("README.md").context;
    assert!(!re(r"back to active").is_match(&ctx), "{ctx}");
    assert!(truthy(&work(&sb, sb.wt("a"))["prepared"]));
    let w = alice.edit("README.md", "# demo", "# alice");
    let post = w.post.unwrap().context;
    assert!(
        re(r"txn #\d+ was prepared \(validated against main@\w+\); this write puts it back to active\. Run `mascc prepare` again").is_match(&post),
        "{post}"
    );
    assert!(work(&sb, sb.wt("a")).get("prepared").is_none());
}
