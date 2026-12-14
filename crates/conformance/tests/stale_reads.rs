//! Conformance: read_version_mismatch. Every committed line that uses an
//! interface must rest on a version of it that agrees with the target it lands on.
//! - The landing gate (landing.reads: read-set): `land` checks each changed line, on the candidate, against the
//!   interfaces it rests on, and each interface change against the concurrent uses it would break. Rejections name the
//!   lines to fix.
//! - The history checker (`history --reads read-set`): bad changes are forced past the gate (`land --force`) so the
//!   checker has to find them in the committed history.

use std::fs;
use std::path::Path;

use mascc_conformance::scenario::{commit_all, is_ancestor, land as land_json, LandResult, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"),
    ("src/util.py", "from app import foo\n"),
    ("README.md", "# demo\n"),
];

const OLD_CALL: (&str, &str) = ("from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(foo(x))\n");
const NEW_CALL: (&str, &str) = ("from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(foo(x, 2), 2)\n");

/// What a scene starts with.
#[derive(Default)]
struct Opts<'a> {
    files: Option<&'a [(&'a str, &'a str)]>,
    policy: Option<Value>,
    carol: bool,
    env: &'a [(&'a str, &'a str)],
}

/// A sandbox with workspaces a and b (and c), and a local policy. The agents: [`agents`].
fn scene(o: Opts) -> Sandbox {
    let wts: &[&str] = if o.carol { &["a", "b", "c"] } else { &["a", "b"] };
    let mut opts = RepoOptions::new().files(o.files.unwrap_or(FILES)).workspaces(wts);
    for (k, v) in o.env {
        opts = opts.env(k, v);
    }
    let sb = Sandbox::with(opts);
    if let Some(p) = &o.policy {
        anomaly_kit::local_policy(&sb, p);
    }
    sb
}

/// alice in wt-a, bob in wt-b.
fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    (ClaudeAgent::new(sb, "alice", sb.wt("a")), ClaudeAgent::new(sb, "bob", sb.wt("b")))
}

fn land(sb: &Sandbox, wt: impl AsRef<Path>) -> LandResult {
    land_json(sb, wt, NO_ARGS)
}

fn show(r: &LandResult) -> String {
    serde_json::to_string_pretty(&r.raw).unwrap_or_default()
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

/// Whether a blocking finding has this kind and a message that `pred` accepts.
fn blocks(r: &LandResult, kind: &str, pred: impl Fn(&str) -> bool) -> bool {
    r.blocking.iter().any(|f| f["kind"] == kind && pred(f["message"].as_str().unwrap_or("")))
}

fn kinds(r: &LandResult) -> Vec<Value> {
    r.blocking.iter().map(|f| f["kind"].clone()).collect()
}

/// A shell command run through the Bash tool (mascc doesn't see which lines it writes).
fn shell(agent: &ClaudeAgent, command: &str, run: impl FnOnce()) -> CallResult {
    agent.bash(command, || {
        run();
        String::new()
    })
}

/// `git <args>` must fail (TS: `assert.throws(() => git(...))`); run as the harness's `git` runs it (HOME = temp dir).
fn git_fails(cwd: impl AsRef<Path>, args: &[&str]) {
    let mut env = process::current_env();
    for (k, v) in GIT_ENV {
        env.insert(k.to_string(), v.to_string());
    }
    env.insert("HOME".into(), std::env::temp_dir().s().to_string());
    kinds::before_git(cwd.as_ref(), args);
    let r = process::spawn(&argv!["git", args], cwd.as_ref(), None, Some(&env));
    assert_ne!(r.code, 0, "git {} should have failed", args.join(" "));
}

/// `history --json --committed --reads read-set <extra>`.
fn history(sb: &Sandbox, extra: &[&str]) -> Value {
    sb.json(&argv![cmd::HISTORY, "--committed", "--reads", "read-set", extra], &sb.main)
}

/// The history checker's view: range granularity and a txn policy.
fn resting(sb: &Sandbox, policy: &str) -> Value {
    history(sb, &["--granularity", "range", "--txn-policy", policy])
}

fn violations(h: &Value) -> Vec<Value> {
    h["readVersion"]["violations"].as_array().cloned().unwrap_or_default()
}

/// Each violation's fields, as arrays.
fn fields(v: &[Value], keys: &[&str]) -> Value {
    Value::Array(v.iter().map(|x| Value::Array(keys.iter().map(|k| x[*k].clone()).collect())).collect())
}

fn read_set() -> Value {
    json!({"landing": {"reads": "read-set"}})
}

/// `{...READ_SET, ...more}`
fn read_set_with(more: Value) -> Value {
    let mut p = read_set();
    p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    p
}

mod gate {
    //! TS describe: 'landing.reads: read-set (the landing gate)'
    use super::*;

    /// bob changes foo's signature and lands through the gate.
    fn bob_changes_foo(sb: &Sandbox, bob: &ClaudeAgent) {
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
        commit_all(sb.wt("b"), "bob: foo signature");
        assert_eq!(land(sb, sb.wt("b")).result, land::LANDED);
    }

    // TS: 'file-local A in a landed test does not turn prose, literals, comments or unrelated bindings into reads'
    #[test]
    fn file_local_a_in_a_landed_test_does_not_turn_prose_literals_comments_or_unrelated_bindings_into_reads() {
        for scope in ["whole", "maximal"] {
            let sb = scene(Opts {
                files: Some(&[("test/git.test.ts", "export {};\n"), ("src/auto.ts", "export {};\n"), ("README.md", "# demo\n")]),
                policy: Some(json!({"landing": {"reads": "read-set", "scope": scope}})),
                ..Default::default()
            });
            let (alice, bob) = agents(&sb);
            alice.edit("README.md", "# demo", "# demo\nA pattern in automation.green must therefore match.");
            alice.edit(
                "src/auto.ts",
                "export {};",
                &[
                    "export {};",
                    "const pattern = /^[A-Za-z_][A-Za-z0-9_]*=/;",
                    "/* A pattern counts only as a command. */",
                    "const text = \"A\";",
                    "const template = `A`;",
                    "function unrelated(A: number) { return A + 1; }",
                ]
                .join("\n"),
            );
            commit_all(sb.wt("a"), "alice: prose and syntax using A");
            bob.edit(
                "test/git.test.ts",
                "export {};",
                "export {};\nconst A = 'a'.repeat(40), B = 'b'.repeat(40);\nfunction test() { const A = 1; return A; }",
            );
            commit_all(sb.wt("b"), "bob: file-local test constants");
            assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
            let res = land(&sb, sb.wt("a"));
            assert_eq!(res.result, land::LANDED, "{scope}: {}", show(&res));
            assert_eq!(violations(&history(&sb, &[])), Vec::<Value>::new());
        }
    }

    // TS: 'even an imported A is not read in literals, comments, property names or shadowed bindings (both landing orders)'
    #[test]
    fn even_an_imported_a_is_not_read_in_literals_comments_property_names_or_shadowed_bindings_both_landing_orders() {
        for definition_first in [true, false] {
            let sb = scene(Opts {
                files: Some(&[("src/api.ts", "export const A = 1;\n"), ("src/auto.ts", "import { A } from './api.js';\n"), ("README.md", "# demo\n")]),
                ..Default::default()
            });
            let (alice, bob) = agents(&sb);
            alice.edit(
                "src/auto.ts",
                "import { A } from './api.js';",
                &[
                    "import { A } from './api.js';",
                    "const pattern = /^[A-Za-z_][A-Za-z0-9_]*=/;",
                    "/* A pattern",
                    "A counts only as a command. */",
                    "const text = \"A\";",
                    "const template = `A`;",
                    "const object = { A: 1 };",
                    "object.A;",
                    "function unrelated(A: number) { return A + 1; }",
                    "function local() { const A = 3; return A; }",
                ]
                .join("\n"),
            );
            alice.edit("README.md", "# demo", "# demo\nA pattern counts only as a command.");
            commit_all(sb.wt("a"), "alice: no reads of imported A");
            bob.edit("src/api.ts", "A = 1", "A = 2");
            commit_all(sb.wt("b"), "bob: change exported A");
            let order = if definition_first { [sb.wt("b"), sb.wt("a")] } else { [sb.wt("a"), sb.wt("b")] };
            for wt in order {
                let res = land(&sb, &wt);
                assert_eq!(res.result, land::LANDED, "{}", show(&res));
            }
            assert_eq!(violations(&history(&sb, &[])), Vec::<Value>::new());
        }
    }

    // TS: 'real imported interfaces still block, including one-letter names, aliases and namespace calls'
    #[test]
    fn real_imported_interfaces_still_block_including_one_letter_names_aliases_and_namespace_calls() {
        let cases: &[(&str, &str, &str, &str, &str)] = &[
            ("export const A = 1;", "import { A } from './api.js';", "console.log(A);", "export const A = 2;", "A"),
            // The import alone never blocks (it depends on the name, not on the value: reexports_and_comments.rs); the use does.
            ("export const DEFAULT_GREEN = 1;", "export {};", "import { DEFAULT_GREEN } from './api.js';\nconst green = DEFAULT_GREEN + 1;", "export const DEFAULT_GREEN = 2;", "DEFAULT_GREEN"),
            ("export function f(x: number) { return x; }", "import { f as run } from './api.js';", "run(1);", "export function f(x: number, y: number) { return x; }", "f"),
            ("export function f(x: number) { return x; }", "import * as api from './api.js';", "api.f(1);", "export function f(x: number, y: number) { return x; }", "f"),
            ("export default function f(x: number) { return x; }", "import run from './api.js';", "run(1);", "export default function f(x: number, y: number) { return x; }", "f"),
        ];
        for &(definition, initial, use_, replacement, symbol) in cases {
            let def_file = format!("{definition}\n");
            let use_file = format!("{initial}\n");
            let files = [("src/api.ts", def_file.as_str()), ("src/use.ts", use_file.as_str())];
            let sb = scene(Opts { files: Some(&files), ..Default::default() });
            let (alice, bob) = agents(&sb);
            alice.edit("src/use.ts", initial, &format!("{initial}\n{use_}"));
            commit_all(sb.wt("a"), "alice: use interface");
            bob.edit("src/api.ts", definition, replacement);
            commit_all(sb.wt("b"), "bob: change interface");
            assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
            let res = land(&sb, sb.wt("a"));
            assert_eq!(res.result, land::REJECTED, "{symbol}: {}", show(&res));
            let pat = re(&format!("uses `?{}`? as", regex::escape(symbol)));
            assert!(blocks(&res, finding::READ_VERSION_MISMATCH, |m| pat.is_match(m)), "{}", show(&res));
        }
    }

    // txn 50 (mascc/semantics, 2026-11-17) was rejected for 21 lines that use `interface Finding` as a type, after main
    // added optional fields to it and reworded comments. A compatible change: those lines land. A required field, or a
    // removed one, still blocks the lines it breaks, named in a short message.
    mod changed_interface {
        //! TS describe: 'a changed interface: only the uses it breaks'
        use super::*;

        const TYPES: &str = "export interface Finding {\n  /** The kind. */\n  kind: string;\n  message: string;\n  callers?: string[];\n}\n";
        const USE: &str = "import type { Finding } from './types.js';\n";
        const LINES: &[&str] = &[
            "export const finding = (over: Partial<Finding> = {}): Finding => ({",
            "  kind: 'ww', message: 'm', ...over,",
            "});",
            "export interface Opts { blocking?: (f: Finding) => boolean }",
            "export function isBlocking(f: Finding, rejectOn: string[]): boolean { return rejectOn.includes(f.kind); }",
            "export const parsed = JSON.parse('{}') as { transactions: Array<{ findings: Finding[] }> };",
        ];

        fn setup() -> Sandbox {
            let sb = scene(Opts { files: Some(&[("src/types.ts", TYPES), ("src/use.ts", USE)]), policy: Some(read_set()), ..Default::default() });
            ClaudeAgent::new(&sb, "alice", sb.wt("a")).read("src/types.ts");
            sb
        }

        fn run(sb: &Sandbox, alice_lines: &[&str], bob_from: &str, bob_to: &str) -> LandResult {
            let (alice, bob) = agents(sb);
            alice.edit("src/use.ts", USE, &format!("{USE}{}\n", alice_lines.join("\n")));
            commit_all(sb.wt("a"), "alice: uses Finding");
            bob.edit("src/types.ts", bob_from, bob_to);
            commit_all(sb.wt("b"), "bob: changes Finding");
            assert_eq!(land(sb, sb.wt("b")).result, land::LANDED);
            land(sb, sb.wt("a"))
        }

        // TS: 'optional fields added and a comment reworded on main: the type-only uses and the construction land'
        #[test]
        fn optional_fields_added_and_a_comment_reworded_on_main_the_type_only_uses_and_the_construction_land() {
            let sb = setup();
            let res = run(
                &sb,
                LINES,
                "  /** The kind. */\n  kind: string;\n  message: string;\n  callers?: string[];\n",
                "  /** What kind of finding. */\n  kind: string;\n  message: string;\n  callers?: string[];\n  direction?: 'incoming' | 'outgoing';\n  level?: 'error' | 'warn';\n",
            );
            assert_eq!(res.result, land::LANDED, "{}", show(&res));
            assert_eq!(res.blocking, Vec::<Value>::new());
        }

        // TS: 'a required field added: the construction without it is rejected, the type annotations are not'
        #[test]
        fn a_required_field_added_the_construction_without_it_is_rejected_the_type_annotations_are_not() {
            let sb = setup();
            let build = "export const g: Finding = { kind: 'ww', message: 'm' };";
            let mut lines = LINES.to_vec();
            lines.push(build);
            let res = run(&sb, &lines, "  message: string;\n", "  message: string;\n  rule: string;\n");
            assert_eq!(res.result, land::REJECTED, "{}", show(&res));
            assert_eq!(res.blocking.len(), 1, "{}", serde_json::to_string_pretty(&res.blocking).unwrap());
            let f = &res.blocking[0];
            assert_eq!(f["kind"], finding::READ_VERSION_MISMATCH);
            assert_eq!(
                f["message"],
                format!("src/use.ts: `{build}` — main: `Finding` gained required field `rule`; your line builds a `Finding` without `rule`")
            );
        }

        // TS: 'a construction that spreads another value in may have the new field: medium, "may be affected", not blocking'
        #[test]
        fn a_construction_that_spreads_another_value_in_may_have_the_new_field_medium_may_be_affected_not_blocking() {
            let sb = setup();
            let res = run(&sb, LINES, "  message: string;\n", "  message: string;\n  rule: string;\n");
            assert_eq!(res.result, land::LANDED, "{}", show(&res));
            let v = violations(&history(&sb, &[]));
            assert_eq!(fields(&v, &["severity", "line"]), json!([["medium", LINES[0]]]));
        }

        // TS: 'a field removed: the line that reads it is rejected, with a short message'
        #[test]
        fn a_field_removed_the_line_that_reads_it_is_rejected_with_a_short_message() {
            let sb = setup();
            let mut lines = LINES.to_vec();
            lines.push("export const calls = (f: Finding) => f.callers ?? [];");
            let res = run(&sb, &lines, "  callers?: string[];\n", "");
            assert_eq!(res.result, land::REJECTED, "{}", show(&res));
            assert_eq!(res.blocking.len(), 1, "{}", serde_json::to_string_pretty(&res.blocking).unwrap());
            let line = "`export const calls = (f: Finding) => f.callers ?? [];`";
            let message = res.blocking[0]["message"].as_str().unwrap();
            assert_eq!(message, format!("src/use.ts: {line} — main: removed `Finding.callers`; your line reads `f.callers`"));
            // JavaScript's length counts UTF-16 code units (the em dash is one).
            assert!(message.encode_utf16().count() - line.encode_utf16().count() <= 200);
        }
    }

    // TS: 'a module-level definition in the same file remains a dependency'
    #[test]
    fn a_module_level_definition_in_the_same_file_remains_a_dependency() {
        let sb = scene(Opts { files: Some(&[("src/auto.ts", "const A = 1;\n\n\nexport function run() { return 0; }\n")]), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.edit("src/auto.ts", "return 0", "return A");
        commit_all(sb.wt("a"), "alice: use module-level A");
        bob.edit("src/auto.ts", "A = 1", "A = 2");
        commit_all(sb.wt("b"), "bob: change module-level A");
        assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::REJECTED, "{}", show(&res));
        assert!(blocks(&res, finding::READ_VERSION_MISMATCH, |m| m.contains("uses A as")));
    }

    // TS: 'a class member does not change the interface of a same-named module binding'
    #[test]
    fn a_class_member_does_not_change_the_interface_of_a_same_named_module_binding() {
        let auto = ["const A = 1;", "", "class Helper { A() { return 0; } }", "", "", "export function run() { return 0; }", ""].join("\n");
        let sb = scene(Opts { files: Some(&[("src/auto.ts", auto.as_str())]), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.edit("src/auto.ts", "function run() { return 0; }", "function run() { return A; }");
        commit_all(sb.wt("a"), "alice: use module A");
        bob.edit("src/auto.ts", "A() {", "A(x: number) {");
        commit_all(sb.wt("b"), "bob: change member A");
        assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::LANDED, "{}", show(&res));
    }

    // TS: 'a call written against the old signature is rejected, naming the line; fixed after a re-read, it lands'
    #[test]
    fn a_call_written_against_the_old_signature_is_rejected_naming_the_line_fixed_after_a_re_read_it_lands() {
        let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob_changes_foo(&sb, &bob);
        let first = land(&sb, sb.wt("a"));
        assert_eq!(first.result, land::REJECTED);
        assert_eq!(first.code, land::exit::REJECTED);
        assert_eq!(kinds(&first), vec![json!(finding::READ_VERSION_MISMATCH)]);
        let msg = first.blocking[0]["message"].as_str().unwrap();
        assert!(
            re(r"`return foo\(foo\(x\)\)` — main: changed the parameters of `foo` \(now `def foo\(a, factor\)`\); your line uses `foo` as `def foo\(a\)`").is_match(msg),
            "{msg}"
        );

        git(sb.wt("a"), &["rebase", "-q", "main"]);
        alice.read("src/app.py");
        alice.edit("src/util.py", "return foo(foo(x))", "return foo(foo(x, 2), 2)");
        commit_all(sb.wt("a"), "alice: fix");
        assert_eq!(land(&sb, sb.wt("a")).result, land::LANDED);
    }

    // TS: 'a call written against what was read that still fits the new signature (a parameter with a default) lands'
    #[test]
    fn a_call_written_against_what_was_read_that_still_fits_the_new_signature_a_parameter_with_a_default_lands() {
        let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=1):");
        commit_all(sb.wt("b"), "bob: foo gains a default");
        assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::LANDED, "{}", show(&res));
    }

    // TS: 'interface-write rule: a signature change over a caller another agent just landed is rejected'
    #[test]
    fn interface_write_rule_a_signature_change_over_a_caller_another_agent_just_landed_is_rejected() {
        // write_skew's outgoing direction (the second lander) reports the same calls earlier, with what to do; this test
        // is about the read-set rule's own dual check, so that direction is off here. So is the sync: main added a call
        // of foo, which bob changes, so mascc would merge main into his workspace (and the dual rule then sees no
        // concurrent use).
        let sb = scene(Opts {
            policy: Some(json!({"landing": {"reads": "read-set"}, "rules": {"write_skew": ["error", {"direction": "incoming"}]}, "automation": {"sync": "advise"}})),
            ..Default::default()
        });
        let (alice, bob) = agents(&sb);
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        assert_eq!(land(&sb, sb.wt("a")).result, land::LANDED);
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // from the old snapshot: misses her call
        commit_all(sb.wt("b"), "bob");
        let res = land(&sb, sb.wt("b"));
        assert_eq!(res.result, land::REJECTED);
        let reason = res.reason.clone().unwrap_or_default();
        assert!(
            re(r"src/util\.py: `return foo\(foo\(x\)\)` \(a concurrent change\): your change: changed the parameters of `foo` \(now `def foo\(a, factor\)`\); that line uses `foo` as `def foo\(a\)`").is_match(&reason),
            "{reason}"
        );
    }

    // TS: "the same with the defaults: mascc merges main into bob's workspace, and write_skew (outgoing) still stops his landing"
    #[test]
    fn the_same_with_the_defaults_mascc_merges_main_into_bobs_workspace_and_write_skew_outgoing_still_stops_his_landing() {
        let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        assert_eq!(land(&sb, sb.wt("a")).result, land::LANDED);
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
        bob.read("README.md"); // a tool call after the sync was due
        commit_all(sb.wt("b"), "bob");
        assert!(is_ancestor(sb.wt("b"), "main", "HEAD"), "main was merged into the workspace");
        let res = land(&sb, sb.wt("b"));
        assert_eq!(res.result, land::REJECTED);
        assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)]);
        let reason = res.reason.clone().unwrap_or_default();
        assert!(re(r"src/util\.py:\d+ does not pass factor, which foo now needs").is_match(&reason), "{reason}");
    }

    // TS: 'a body-only change of a called function does not block'
    #[test]
    fn a_body_only_change_of_a_called_function_does_not_block() {
        let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(x) * 2\n");
        commit_all(sb.wt("a"), "alice");
        bob.edit("src/app.py", "return a * RATE", "return a * RATE * 2");
        commit_all(sb.wt("b"), "bob");
        assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
        assert_eq!(land(&sb, sb.wt("a")).result, land::LANDED);
    }

    // TS: "a line resting on another agent's uncommitted change stalls until that agent lands"
    #[test]
    fn a_line_resting_on_another_agents_uncommitted_change_stalls_until_that_agent_lands() {
        let sb = scene(Opts { policy: Some(read_set_with(json!({"warn": {"enabled": true}}))), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.start();
        bob.start();
        alice.read("src/app.py");
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // uncommitted: alice is told
        alice.edit("src/util.py", NEW_CALL.0, NEW_CALL.1);
        commit_all(sb.wt("a"), "alice");
        let early = land(&sb, sb.wt("a"));
        let reason = early.reason.clone().unwrap_or_default();
        assert_eq!(early.result, land::DEFERRED, "{reason}");
        assert_eq!(early.code, land::exit::DEFERRED);
        assert!(re(r"waiting for txn #\d+ to land").is_match(&reason), "{reason}");
        commit_all(sb.wt("b"), "bob");
        assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
        assert_eq!(land(&sb, sb.wt("a")).result, land::LANDED);
    }

    // The long-lived benchmark's rename (seed 3), under read-set: told that a peer renamed h2 to h2_v2, the work kept
    // calling h2.h2(x), the name the target still has. The line rests on the peer's version, but the form it uses is
    // the target's. (diff.rs has the parameter cases after a warning that shows code, without the kind.)
    // TS: "a line is judged by the form it uses: the target's form of a peer's unlanded change lands, the peer's waits"
    #[test]
    fn a_line_is_judged_by_the_form_it_uses_the_targets_form_of_a_peers_unlanded_change_lands_the_peers_waits() {
        let h: &[(&str, &str)] = &[
            ("pkg/__init__.py", ""),
            ("pkg/h2.py", "def h2(x):\n    return x + 2\n"),
            ("pkg/m5.py", "from pkg import h2\n\n\ndef m5(x):\n    return x\n"),
        ];
        let rename = ("def h2(x):", "def h2_v2(x):");
        let params = ("def h2(x):", "def h2(x, scale):");
        let cases = [
            (rename, "h2.h2(x)", false),    // the target's name
            (rename, "h2.h2_v2(x)", true),  // the peer's name
            (params, "h2.h2(x)", false),    // fits the target's parameters
            (params, "h2.h2(x, 2)", true),  // only the peer's parameters accept it
        ];
        for (peer, mine, blocked) in cases {
            let sb = scene(Opts {
                files: Some(h),
                policy: Some(read_set_with(json!({"rules": {"dirty_read": ["error", {"contention": "reject"}]}, "warn": {"enabled": true}}))),
                ..Default::default()
            });
            let (alice, bob) = agents(&sb);
            alice.start();
            bob.start();
            alice.read("pkg/h2.py");
            bob.edit("pkg/h2.py", peer.0, peer.1); // uncommitted: alice is told
            alice.edit("pkg/m5.py", "    return x\n", &format!("    return {mine}\n"));
            commit_all(sb.wt("a"), "alice");
            let res = land(&sb, sb.wt("a"));
            if blocked {
                assert_ne!(res.result, land::LANDED, "{mine}: {}", show(&res));
                assert!(blocks(&res, finding::READ_VERSION_MISMATCH, |m| m.contains("pkg/m5.py")), "{mine}: {}", show(&res));
            } else {
                assert_eq!(res.result, land::LANDED, "{mine}: {}", show(&res));
            }
        }
    }

    // The long benchmark under read-set (2026-11-15, warn+refresh seed 1): told that t3 added a parameter to h0 (its
    // final version, so the notice counted as t2's latest view of h0), t2 kept writing `h0.h0(x)`; t3 landed, then t2's
    // landing passed the gate and broke main. The line rested on the version main has, but uses the form only the old
    // one accepts.
    // TS: "told of a peer's new signature, a line that still calls the old way is rejected once the peer has landed"
    #[test]
    fn told_of_a_peers_new_signature_a_line_that_still_calls_the_old_way_is_rejected_once_the_peer_has_landed() {
        let h: &[(&str, &str)] = &[
            ("pkg/__init__.py", ""),
            ("pkg/h0.py", "def h0(x):\n    return x + 7\n"),
            ("pkg/m10.py", "from pkg import h0\n\n\ndef f10_0(x):\n    return h0.h0(x) + 2\n"),
            ("pkg/m11.py", "from pkg import h0\n"),
            ("README.md", "# demo\n"),
        ];
        for (mine, rejected) in [("2 * h0.h0(x) + 9", true), ("2 * h0.h0(x, 1) + 9", false)] {
            let sb = scene(Opts {
                files: Some(h),
                policy: Some(read_set_with(json!({"warn": {"enabled": true}, "automation": {"sync": "advise"}}))),
                ..Default::default()
            });
            let (alice, bob) = agents(&sb);
            alice.start();
            bob.start();
            alice.read("pkg/h0.py");
            bob.edit("pkg/h0.py", "def h0(x):\n    return x + 7", "def h0(x, scale):\n    return (x + 7) * scale"); // uncommitted: alice is told
            bob.edit("pkg/m10.py", "h0.h0(x) + 2", "h0.h0(x, 1) + 2");
            alice.read("README.md"); // the notice is delivered here, before her write
            alice.edit("pkg/m11.py", "from pkg import h0\n", &format!("from pkg import h0\n\n\ndef f11_0(x):\n    return {mine}\n"));
            commit_all(sb.wt("a"), "alice");
            commit_all(sb.wt("b"), "bob");
            assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
            let res = land(&sb, sb.wt("a"));
            if rejected {
                assert_eq!(res.result, land::REJECTED, "{mine}: {}", show(&res));
                let line = format!("`return {mine}`");
                assert!(blocks(&res, finding::READ_VERSION_MISMATCH, |m| m.contains(&line)), "{mine}: {}", show(&res));
                // What warn+check said of the same line in that seed (it was written before the notice there).
                assert!(
                    res.blocking.iter().any(|f| f["message"].as_str().unwrap_or("").contains(
                        "main: changed the parameters of `h0` (now `def h0(x, scale)`); your line uses `h0` as `def h0(x)`"
                    )),
                    "{}",
                    serde_json::to_string_pretty(&res.blocking).unwrap()
                );
            } else {
                assert_eq!(res.result, land::LANDED, "{mine}: {}", show(&res));
            }
        }
    }

    // 2026-11-06: green-explain was rejected (ww) because green-quoted had rewritten the same function; it rebased,
    // resolved the conflict with a shell command (so mascc never saw which lines it wrote) and called green-quoted's new
    // helper. The second landing was rejected as if those lines had been written before the rebase.
    mod after_rebase {
        //! TS describe: 'after a rebase onto the target'
        use super::*;

        const HELPER: &str = "def scale(a, k):\n    return a * k\n\n\ndef foo(a):\n    return scale(a, RATE)\n";

        fn resolved() -> String {
            format!("RATE = 3\n\n\n{}", HELPER.replace("return scale(a, RATE)", "return scale(a, RATE) + 1"))
        }

        /// bob rewrites foo around a new helper and lands; alice changed foo too, is rejected (ww), rebases and resolves
        /// the conflict with a shell command, using bob's helper.
        fn rebased_onto_helper(sb: &Sandbox) {
            let (alice, bob) = agents(sb);
            alice.read("src/app.py");
            alice.edit("src/app.py", "return a * RATE", "return a * RATE + 1");
            commit_all(sb.wt("a"), "alice: foo + 1");
            bob.edit("src/app.py", "def foo(a):\n    return a * RATE\n", HELPER);
            commit_all(sb.wt("b"), "bob: foo through scale");
            assert_eq!(land(sb, sb.wt("b")).result, land::LANDED);
            let first = land(sb, sb.wt("a"));
            assert_eq!(first.result, land::REJECTED);
            assert!(first.blocking.iter().any(|f| f["kind"] == finding::WW), "{}", show(&first));
            shell(&alice, "git rebase main", || git_fails(sb.wt("a"), &["rebase", "-q", "main"]));
            shell(&alice, "python3 resolve.py", || fs::write(sb.wt("a").join("src/app.py"), resolved()).unwrap());
            git(sb.wt("a"), &["add", "-A"]);
            git(sb.wt("a"), &["-c", "core.editor=true", "rebase", "--continue"]);
        }

        // TS: 'a line written while resolving the conflict rests on the new base: it lands with no findings'
        #[test]
        fn a_line_written_while_resolving_the_conflict_rests_on_the_new_base_it_lands_with_no_findings() {
            let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
            rebased_onto_helper(&sb);
            let res = land(&sb, sb.wt("a"));
            assert_eq!(res.result, land::LANDED, "{}", show(&res));
            assert_eq!(res.blocking, Vec::<Value>::new());
        }

        // TS: 'a change that lands on the target after the rebase is still found'
        #[test]
        fn a_change_that_lands_on_the_target_after_the_rebase_is_still_found() {
            let sb = scene(Opts { policy: Some(read_set()), carol: true, ..Default::default() });
            rebased_onto_helper(&sb);
            let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c"));
            git(sb.wt("c"), &["rebase", "-q", "main"]);
            carol.edit("src/app.py", "def scale(a, k):", "def scale(a, k, digits):");
            carol.edit("src/app.py", "return scale(a, RATE)", "return scale(a, RATE, 2)");
            commit_all(sb.wt("c"), "carol: scale rounds");
            assert_eq!(land(&sb, sb.wt("c")).result, land::LANDED);
            let res = land(&sb, sb.wt("a"));
            assert_eq!(res.result, land::REJECTED, "{}", show(&res));
            assert!(
                blocks(&res, finding::READ_VERSION_MISMATCH, |m| m.contains(
                    "`return scale(a, RATE) + 1` — main: changed the parameters of `scale` (now `def scale(a, k, digits)`); your line uses `scale` as `def scale(a, k)`"
                )),
                "{}",
                show(&res)
            );
        }

        // TS: 'a rebase that carries along a call to the old signature is still found'
        #[test]
        fn a_rebase_that_carries_along_a_call_to_the_old_signature_is_still_found() {
            for how in ["Edit", "Bash"] {
                let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
                let (alice, bob) = agents(&sb);
                alice.read("src/app.py");
                if how == "Edit" {
                    alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
                } else {
                    shell(&alice, "python3 add_twice.py", || fs::write(sb.wt("a").join("src/util.py"), OLD_CALL.1).unwrap());
                }
                commit_all(sb.wt("a"), "alice");
                bob_changes_foo(&sb, &bob);
                shell(&alice, "git rebase main", || {
                    git(sb.wt("a"), &["rebase", "-q", "main"]);
                }); // no textual conflict
                alice.read("src/app.py"); // a read after the rebase doesn't fix a line written before it
                let res = land(&sb, sb.wt("a"));
                assert_eq!(res.result, land::REJECTED, "{how}: {}", show(&res));
                assert!(
                    blocks(&res, finding::READ_VERSION_MISMATCH, |m| m.contains(
                        "`return foo(foo(x))` — main: changed the parameters of `foo` (now `def foo(a, factor)`); your line uses `foo` as `def foo(a)`"
                    )),
                    "{how}: {}",
                    show(&res)
                );
            }
        }

        // TS: 'merging the target into the branch works the same way'
        #[test]
        fn merging_the_target_into_the_branch_works_the_same_way() {
            let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
            let (alice, bob) = agents(&sb);
            alice.read("src/app.py");
            alice.edit("src/app.py", "return a * RATE", "return a * RATE + 1");
            commit_all(sb.wt("a"), "alice: foo + 1");
            bob.edit("src/app.py", "def foo(a):\n    return a * RATE\n", HELPER);
            commit_all(sb.wt("b"), "bob: foo through scale");
            assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
            assert_eq!(land(&sb, sb.wt("a")).result, land::REJECTED);
            shell(&alice, "git merge main", || git_fails(sb.wt("a"), &["merge", "-q", "main"]));
            shell(&alice, "python3 resolve.py", || fs::write(sb.wt("a").join("src/app.py"), resolved()).unwrap());
            commit_all(sb.wt("a"), "alice: merge main");
            let res = land(&sb, sb.wt("a"));
            assert_eq!(res.result, land::LANDED, "{}", show(&res));
        }
    }

    // TS: '--force skips the read-set rule'
    #[test]
    fn force_skips_the_read_set_rule() {
        let sb = scene(Opts { policy: Some(read_set()), ..Default::default() });
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob_changes_foo(&sb, &bob);
        assert_eq!(sb.mascc(&argv![cmd::LAND, "--force"], sb.wt("a")).code, land::exit::LANDED);
    }
}

// These tests are about the advice to bring main in, and about history after the agents' own merges: mascc must not
// bring main into the workspaces itself (automation.sync auto, the default; sync.rs covers it).
mod history_checker {
    //! TS describe: 'read-set rule in the history checker (history --reads read-set)'
    use super::*;

    const ADVISE: &[(&str, &str)] = &[(env::SYNC, "advise")];

    fn force(sb: &Sandbox, wt: impl AsRef<Path>) {
        let r = sb.mascc(&argv![cmd::LAND, "--force"], wt);
        assert_eq!(r.code, land::exit::LANDED, "{}{}", r.stdout, r.stderr);
    }

    /// bob changes foo's signature and lands (forced).
    fn bob_changes_foo(sb: &Sandbox, bob: &ClaudeAgent) {
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
        commit_all(sb.wt("b"), "bob: foo signature");
        force(sb, sb.wt("b"));
    }

    fn hscene(carol: bool, policy: Option<Value>) -> Sandbox {
        scene(Opts { carol, policy, env: ADVISE, ..Default::default() })
    }

    // TS: 'stale read at the snapshot: a call written against the old signature'
    #[test]
    fn stale_read_at_the_snapshot_a_call_written_against_the_old_signature() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob_changes_foo(&sb, &bob);
        force(&sb, sb.wt("a"));
        let h = resting(&sb, "branch");
        assert_eq!(h["verdict"], "below-snapshot-isolation");
        assert_eq!(fields(&violations(&h), &["symbol", "restsOn", "dirty"]), json!([["foo", "read", false]]));
    }

    // TS: 'write skew: never read, rests on the workspace version'
    #[test]
    fn write_skew_never_read_rests_on_the_workspace_version() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob_changes_foo(&sb, &bob);
        force(&sb, sb.wt("a"));
        assert_eq!(fields(&violations(&resting(&sb, "branch")), &["symbol", "restsOn"]), json!([["foo", "workspace"]]));
    }

    // TS: 'a rebase in between: the line written before it still rests on the old read'
    #[test]
    fn a_rebase_in_between_the_line_written_before_it_still_rests_on_the_old_read() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob_changes_foo(&sb, &bob);
        git(sb.wt("a"), &["rebase", "-q", "main"]);
        force(&sb, sb.wt("a"));
        assert_eq!(violations(&resting(&sb, "branch")).len(), 1);
    }

    // TS: 'a clean rebase, then an ordinary git merge (not mascc land): still flagged'
    #[test]
    fn a_clean_rebase_then_an_ordinary_git_merge_not_mascc_land_still_flagged() {
        // Found by the long-lived sweep: the rebase left the branch's reflog without its commits (so the transaction
        // stayed open), and its change was measured from before the rebase (so bob's signature change looked like
        // alice's own).
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "alice");
        bob_changes_foo(&sb, &bob);
        git(sb.wt("a"), &["rebase", "-q", "main"]);
        git(&sb.main, &["merge", "-q", "--no-ff", "--no-edit", "a"]);
        assert_eq!(fields(&violations(&resting(&sb, "branch")), &["symbol", "restsOn"]), json!([["foo", "read"]]));
    }

    // TS: 'a re-read clears only lines written after it'
    #[test]
    fn a_re_read_clears_only_lines_written_after_it() {
        for fix in [true, false] {
            let sb = hscene(false, None);
            let (alice, bob) = agents(&sb);
            alice.read("src/app.py");
            alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
            commit_all(sb.wt("a"), "alice 1");
            bob_changes_foo(&sb, &bob);
            git(sb.wt("a"), &["rebase", "-q", "main"]);
            alice.read("src/app.py");
            if fix {
                alice.edit("src/util.py", "return foo(foo(x))", "return foo(foo(x, 2), 2)");
            } else {
                alice.edit("src/util.py", "from app import foo\n", "from app import foo  # unrelated\n");
            }
            commit_all(sb.wt("a"), "alice 2");
            force(&sb, sb.wt("a"));
            assert_eq!(
                violations(&resting(&sb, "branch")).len(),
                if fix { 0 } else { 1 },
                "{}",
                if fix { "the fix was written after the re-read" } else { "the old call was not rewritten" }
            );
        }
    }

    // TS: 'notices: a dirty read lands before its sender; a notice arriving after the write does not inform it'
    #[test]
    fn notices_a_dirty_read_lands_before_its_sender_a_notice_arriving_after_the_write_does_not_inform_it() {
        // 'adapt': alice adapts to bob's uncommitted signature and lands first. 'late': she wrote the old call before
        // hearing.
        for order in ["adapt", "late"] {
            let sb = hscene(false, Some(json!({"warn": {"enabled": true}})));
            let (alice, bob) = agents(&sb);
            alice.start();
            bob.start();
            alice.read("src/app.py");
            if order == "late" {
                alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1); // written before the notice
            }
            bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // uncommitted: alice is told
            if order == "adapt" {
                alice.edit("src/util.py", NEW_CALL.0, NEW_CALL.1);
            } else {
                alice.read("README.md"); // the notice is delivered here, after her write
            }
            commit_all(sb.wt("a"), "alice");
            if order == "late" {
                // bob lands first: alice's old call, written before she heard, rests on her read, not on the notice
                commit_all(sb.wt("b"), "bob");
                force(&sb, sb.wt("b"));
            }
            force(&sb, sb.wt("a")); // 'adapt': alice lands first, on a version main doesn't have
            let h = resting(&sb, "branch");
            let v = violations(&h);
            assert_eq!(v.len(), 1, "{}", serde_json::to_string_pretty(&h["readVersion"]).unwrap());
            let got = json!([v[0]["restsOn"], v[0]["dirty"]]);
            if order == "adapt" {
                assert_eq!(got, json!(["notice", true]), "she acted on a version main never had");
            } else {
                assert_eq!(got, json!(["read", false]));
            }
        }
    }

    // TS: 'interface-write rule: changing a signature a concurrent change started using (reverse write skew)'
    #[test]
    fn interface_write_rule_changing_a_signature_a_concurrent_change_started_using_reverse_write_skew() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1); // a new caller of foo(a): valid when it lands
        commit_all(sb.wt("a"), "alice");
        force(&sb, sb.wt("a"));
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // from the old snapshot: misses her call
        commit_all(sb.wt("b"), "bob");
        force(&sb, sb.wt("b"));
        let v = violations(&resting(&sb, "branch"));
        assert_eq!(fields(&v, &["kind", "symbol", "line"]), json!([["interface-write", "foo", "return foo(foo(x))"]]));
    }

    // TS: 'a notice about another part of the file does not replace what the agent knew about the symbol'
    #[test]
    fn a_notice_about_another_part_of_the_file_does_not_replace_what_the_agent_knew_about_the_symbol() {
        // Found by the sweeps: carol's uncommitted edit elsewhere in app.py was taken as alice's latest view of foo.
        let sb = hscene(true, Some(json!({"warn": {"enabled": true}})));
        let (alice, bob) = agents(&sb);
        let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c"));
        bob_changes_foo(&sb, &bob);
        git(sb.wt("a"), &["rebase", "-q", "main"]); // alice's snapshot has foo(a, factor)
        alice.start();
        carol.start();
        alice.read("src/app.py");
        carol.edit("src/app.py", "RATE = 3", "RATE = 4"); // from the old snapshot: her version still has foo(a)
        alice.read("README.md"); // the notice is delivered here
        alice.edit("src/util.py", NEW_CALL.0, NEW_CALL.1);
        commit_all(sb.wt("a"), "alice");
        force(&sb, sb.wt("a"));
        assert_eq!(violations(&resting(&sb, "branch")), Vec::<Value>::new());
    }

    // TS: 'interface-write rule: the same interface change landing twice invalidates nothing'
    #[test]
    fn interface_write_rule_the_same_interface_change_landing_twice_invalidates_nothing() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
        bob.edit("src/util.py", NEW_CALL.0, NEW_CALL.1);
        commit_all(sb.wt("b"), "bob");
        force(&sb, sb.wt("b"));
        alice.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // concurrently, the same change
        commit_all(sb.wt("a"), "alice");
        force(&sb, sb.wt("a"));
        assert_eq!(violations(&resting(&sb, "branch")), Vec::<Value>::new());
    }

    // TS: 'body-only changes and symbols the change modified itself are not violations'
    #[test]
    fn body_only_changes_and_symbols_the_change_modified_itself_are_not_violations() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(x) * 2\n");
        commit_all(sb.wt("a"), "alice");
        bob.edit("src/app.py", "return a * RATE", "return a * RATE * 2"); // body only
        commit_all(sb.wt("b"), "bob");
        force(&sb, sb.wt("b"));
        force(&sb, sb.wt("a"));
        assert_eq!(violations(&resting(&sb, "branch")).len(), 0);
    }

    // TS: 'checkpoint policy: a stale line a later checkpoint of the same landing repaired was never committed'
    #[test]
    fn checkpoint_policy_a_stale_line_a_later_checkpoint_of_the_same_landing_repaired_was_never_committed() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "c1 old call");
        bob_changes_foo(&sb, &bob);
        git(sb.wt("a"), &["rebase", "-q", "main"]);
        alice.read("src/app.py");
        alice.edit("src/util.py", "return foo(foo(x))", "return foo(foo(x, 2), 2)");
        commit_all(sb.wt("a"), "c2 repair");
        force(&sb, sb.wt("a"));
        assert_eq!(violations(&resting(&sb, "checkpoint")), Vec::<Value>::new());
    }

    // TS: 'checkpoint policy: one micro-transaction per commit; only the stale one is flagged'
    #[test]
    fn checkpoint_policy_one_micro_transaction_per_commit_only_the_stale_one_is_flagged() {
        let sb = hscene(false, None);
        let (alice, bob) = agents(&sb);
        alice.read("src/app.py");
        alice.edit("README.md", "# demo", "# demo, by alice");
        commit_all(sb.wt("a"), "c1 readme");
        alice.edit("src/util.py", OLD_CALL.0, OLD_CALL.1);
        commit_all(sb.wt("a"), "c2 old call");
        bob_changes_foo(&sb, &bob);
        force(&sb, sb.wt("a"));
        let h = resting(&sb, "checkpoint");
        let alice_txn = sb.sql("SELECT id FROM txn_workspace WHERE locator = ? ORDER BY id LIMIT 1", &[json!(sb.wt("a").s())])[0]["id"].clone();
        let prefix = format!("cp:{alice_txn}:");
        let mine: Vec<Value> = h["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["key"].as_str().unwrap_or("").starts_with(&prefix))
            .map(|t| json!([t["key"], t["status"]]))
            .collect();
        assert_eq!(mine, vec![json!([format!("cp:{alice_txn}:0"), "committed"]), json!([format!("cp:{alice_txn}:1"), "committed"])]);
        let v = violations(&h);
        assert_eq!(v.len(), 1);
        let line = v[0]["line"].as_str().unwrap();
        assert!(re(r"foo\(foo\(x\)\)").is_match(line), "{line}");
    }

    // After landing, the branch (and with it its reflog) is often deleted: the tip before the rebase then comes from
    // the HEADs mascc recorded.
    // TS: 'a rebase whose branch is gone: lines written resolving it rest on the new base, carried ones on the old'
    #[test]
    fn a_rebase_whose_branch_is_gone_lines_written_resolving_it_rest_on_the_new_base_carried_ones_on_the_old() {
        let helper = "def scale(a, k):\n    return a * k\n\n\ndef foo(a):\n    return scale(a, RATE)\n";
        for carried in [false, true] {
            let sb = hscene(false, None);
            let (alice, bob) = agents(&sb);
            alice.read("src/app.py");
            alice.edit("src/app.py", "return a * RATE", "return a * RATE + 1");
            let rated = "from app import RATE\n\n\ndef rated(x):\n    return x * RATE\n";
            if carried {
                shell(&alice, "python3 add_rated.py", || fs::write(sb.wt("a").join("src/util.py"), rated).unwrap());
            }
            commit_all(sb.wt("a"), "alice");
            bob.edit("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n", &format!("RATE = 4\n\n\n{helper}"));
            commit_all(sb.wt("b"), "bob");
            force(&sb, sb.wt("b"));
            shell(&alice, "git rebase main", || git_fails(sb.wt("a"), &["rebase", "-q", "main"]));
            shell(&alice, "python3 resolve.py", || {
                fs::write(
                    sb.wt("a").join("src/app.py"),
                    format!("RATE = 4\n\n\n{}", helper.replace("return scale(a, RATE)", "return scale(a, RATE) + 1")),
                )
                .unwrap()
            });
            git(sb.wt("a"), &["add", "-A"]);
            git(sb.wt("a"), &["-c", "core.editor=true", "rebase", "--continue"]);
            force(&sb, sb.wt("a"));
            sb.remove_workspace("a");
            // (Removing a clone already deleted its branch in the main checkout's repository: its commits are on main.)
            let _ = git_ok(&sb.main, &["branch", "-D", "a"]);
            let v = violations(&resting(&sb, "branch"));
            // carried: written before the rebase (by a script, after the read of app.py: the hook diffs a file the
            // script made against HEAD, so the lines have their time and rest on that read), against RATE = 3; main has 4.
            // The import line depends on the name alone, not on RATE's value: only the line that uses the value rests on it.
            let expected = if carried {
                json!([["RATE", "return x * RATE", "read"]])
            } else {
                json!([])
            };
            assert_eq!(fields(&v, &["symbol", "line", "restsOn"]), expected, "{}", serde_json::to_string(&v).unwrap());
        }
    }
}

// Seen in use: two workers got ~15 high stale reads each on files they had only searched (a Grep's hits, the file never
// opened). A read by search alone is weaker evidence than a read of the file: such a stale read is at most medium (it
// warns, never blocks), and `mascc land` folds them into one line ("N files you only searched changed"). A file the
// agent read is judged as before.
#[test]
fn a_stale_read_of_a_file_only_searched_is_at_most_medium_and_folded_into_one_line() {
    let files: &[(&str, &str)] = &[
        ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"),
        ("src/geo.py", "SIDE = 2\n\n\ndef area(w):\n    return w * SIDE\n"),
        ("README.md", "# demo\n"),
    ];
    for opened in [false, true] {
        // By lines: a read of changed lines, by work that writes, is high.
        let sb = scene(Opts { files: Some(files), policy: Some(json!({"landing": {"stale_reads": "lines"}})), ..Default::default() });
        let (alice, bob) = agents(&sb);
        // alice searches for RATE and SIDE (content mode: the matching lines), and changes code that uses them.
        for (f, l, t) in [("src/app.py", 5, "    return a * RATE"), ("src/geo.py", 5, "    return w * SIDE")] {
            let abs = sb.wt("a").join(f);
            alice.call("Grep", json!({"pattern": "RATE|SIDE", "path": abs.s(), "output_mode": "content", "-n": true}), || {
                json!({"mode": "content", "content": format!("{}:{l}:{t}", abs.s()), "numLines": 1, "filenames": []})
            });
        }
        if opened {
            alice.read("src/app.py");
        }
        alice.write("src/use.py", "from app import foo\nfrom geo import area\n\n\ndef g():\n    return foo(2) + area(3)\n");
        alice.commit("alice: readme");
        bob.edit("src/app.py", "return a * RATE", "return a * RATE + 1");
        bob.edit("src/geo.py", "return w * SIDE", "return w * SIDE + 1");
        bob.commit("bob: plus one");
        assert_eq!(land(&sb, sb.wt("b")).result, land::LANDED);
        let check = scenario::check(&sb, sb.wt("a"), NO_ARGS);
        let stale: Vec<String> = check.iter().filter(|f| f["kind"] == "stale_read").map(|f| format!("{} {}", f["path"].as_str().unwrap(), f["severity"].as_str().unwrap())).collect();
        if opened {
            assert!(stale.iter().any(|s| s == "src/app.py high"), "a file read is judged as a read: {stale:?}");
            assert!(stale.iter().any(|s| s == "src/geo.py medium"), "{stale:?}");
        } else {
            assert_eq!(stale, ["src/app.py medium", "src/geo.py medium"], "{check:?}");
            let text = sb.mascc(&argv![cmd::CHECK], sb.wt("a"));
            assert!(text.stdout.contains("2 files you only searched changed on main since"), "{}", text.stdout);
            assert!(!text.stdout.contains("src/app.py:"), "folded: {}", text.stdout);
            let out = sb.mascc(&argv![cmd::LAND], sb.wt("a"));
            assert_eq!(out.code, land::exit::LANDED, "{}{}", out.stdout, out.stderr);
        }
    }
}
