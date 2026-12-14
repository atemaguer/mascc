//! Conformance: an exported constant object literal (`export const ENV = { … } as const`) is judged key by key, as an
//! interface's fields are. A key added to such an object on main once blocked four landings whose lines read
//! other keys (read_version_mismatch, at high severity, with both versions clipped to the same text).

use mascc_conformance::scenario::{commit_all, land, LandResult, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const NAMES: &str = "// The environment variables the tool reads.
export const ENV = {
  home: 'APP_HOME',
  agent: 'APP_AGENT',
  hookMarker: 'APP_HOOK',
} as const;
";

fn files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("src/names.ts", NAMES),
        ("src/main.ts", "import { ENV } from './names.js';\n\nexport const home = (): string | undefined => process.env[ENV.home];\n"),
        ("README.md", "# demo\n"),
    ]
}

/// Alice reads src/names.ts, then writes a line that uses `ENV.<key>`; bob changes ENV and lands first.
fn race(bob_edit: (&str, &str), key: &str) -> (Sandbox, LandResult) {
    let sb = Sandbox::with(RepoOptions::new().files(&files()));
    let res = {
        let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
        let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
        alice.read("src/names.ts");
        alice.write(
            "src/agent.ts",
            &format!("import {{ ENV }} from './names.js';\n\nexport const agent = (): string | undefined => process.env[ENV.{key}];\n"),
        );
        commit_all(sb.wt("a"), &format!("alice: read ENV.{key}"));
        bob.read("src/names.ts");
        bob.edit("src/names.ts", bob_edit.0, bob_edit.1);
        commit_all(sb.wt("b"), "bob: change ENV");
        assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
        land(&sb, sb.wt("a"), NO_ARGS)
    };
    (sb, res)
}

const ADD: (&str, &str) =
    ("  hookMarker: 'APP_HOOK',\n", "  hookMarker: 'APP_HOOK',\n  hookSpentMs: 'APP_HOOK_SPENT_MS',\n  syncBudgetMs: 'APP_SYNC_BUDGET_MS',\n");
const REMOVE: (&str, &str) =
    ("  agent: 'APP_AGENT',\n  hookMarker: 'APP_HOOK',\n", "  hookMarker: 'APP_HOOK',\n  hookSpentMs: 'APP_HOOK_SPENT_MS',\n");

// TS: 'keys added on main: a line written against the old version that reads a key both versions have lands'
#[test]
fn keys_added_on_main_a_line_written_against_the_old_version_that_reads_a_key_both_versions_have_lands() {
    let (sb, res) = race(ADD, "agent");
    assert_eq!(
        json!([res.code, res.result, res.blocking]),
        json!([land::exit::LANDED, land::LANDED, []]),
        "{}",
        serde_json::to_string_pretty(&res.raw).unwrap()
    );
    assert!(Regex::new("hookSpentMs").unwrap().is_match(&git(&sb.main, &["show", "main:src/names.ts"])));
    assert!(Regex::new(r"ENV\.agent").unwrap().is_match(&git(&sb.main, &["show", "main:src/agent.ts"])));
}

// TS: 'a key removed on main: a line that reads it is rejected, and the message names the key'
#[test]
fn a_key_removed_on_main_a_line_that_reads_it_is_rejected_and_the_message_names_the_key() {
    let (_sb, res) = race(REMOVE, "agent");
    assert_eq!(
        json!([res.code, res.result]),
        json!([land::exit::REJECTED, land::REJECTED]),
        "{}",
        serde_json::to_string_pretty(&res.raw).unwrap()
    );
    let f = res
        .blocking
        .iter()
        .find(|x| x["kind"] == finding::READ_VERSION_MISMATCH && x["path"] == "src/agent.ts")
        .unwrap_or_else(|| panic!("{}", to_json(&Value::Array(res.blocking.clone()))));
    assert_eq!(f["severity"], "high");
    assert!(Regex::new(r"`ENV\.agent`").unwrap().is_match(f["message"].as_str().unwrap()), "{}", f["message"]);
    assert!(res.blocking.iter().all(|x| x["path"] != "src/main.ts"), "a line that reads a key main still has is not blocked");
}
