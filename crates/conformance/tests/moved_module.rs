//! Conformance: a branch that moves a module (git mv src/overlaps.ts src/contention.ts) and updates its importers in
//! the same branch breaks no call: the landing check judges the calls in the merged result and treats the function as
//! moved, not removed. Replays txn #47, which landed only with --force ("main has 6 calls of classify that
//! your change breaks (you removed classify)"). A caller on main that still imports the old module is broken.

use std::fs;

use mascc_conformance::scenario::{commit_all, land, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::json;

const OVERLAPS: &str = "// overlaps\nexport function classify(a: number, b: number): string {\n  return a > b ? \"x\" : \"y\";\n}\n\nexport function other(): number {\n  return 1;\n}\n";
const QUERY: &str = "import { classify } from '../src/overlaps.js';\n\nexport function q1(): string {\n  return classify(1, 2);\n}\n\nexport function q2(): string {\n  return classify(3, 4) + classify(5, 6);\n}\n";
const FILES: &[(&str, &str)] = &[("src/overlaps.ts", OVERLAPS), ("test/query.ts", QUERY), ("README.md", "# demo\n")];

fn team() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a"]));
    let policy = json!({
        "version": 1, "landing": {"scope": "whole"}, "automation": {"boundaries": "manual", "landing": "manual", "sync": "advise"},
    });
    fs::write(sb.store_path().parent().unwrap().join("policy.json"), to_json(&policy)).unwrap();
    sb
}

/// Work a moves src/overlaps.ts to src/contention.ts (the same body); `update_importer`: also fixes test/query.ts.
fn move_module(sb: &Sandbox, update_importer: bool) {
    let wt = sb.wt("a");
    let agent = ClaudeAgent::new(sb, "sess-a", &wt);
    agent.write("src/contention.ts", &OVERLAPS.replace("// overlaps", "// contention"));
    if update_importer {
        agent.write("test/query.ts", &QUERY.replace("../src/overlaps.js", "../src/contention.js"));
    }
    git(&wt, &["rm", "-q", "src/overlaps.ts"]);
    commit_all(&wt, "move overlaps to contention");
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap()
}

// TS: 'moving a module and updating its importer in the same branch breaks no call'
#[test]
fn moving_a_module_and_updating_its_importer_in_the_same_branch_breaks_no_call() {
    let sb = team();
    move_module(&sb, true);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
}

// TS: 'the same move with the importer also changed on main (merged cleanly) still breaks no call'
#[test]
fn the_same_move_with_the_importer_also_changed_on_main_merged_cleanly_still_breaks_no_call() {
    let sb = team();
    move_module(&sb, true);
    // main adds a line elsewhere in the importer: the merge keeps the branch's import.
    sb.write_file(&sb.main, "test/query.ts", &format!("{QUERY}\nexport const N = 1;\n"));
    commit_all(&sb.main, "main: touch the importer");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
}

// TS: "a module moved without updating an importer on main: the importer's calls break"
#[test]
fn a_module_moved_without_updating_an_importer_on_main_the_importers_calls_break() {
    let sb = team();
    move_module(&sb, false);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    let classify = Regex::new("classify").unwrap();
    let query = Regex::new(r"test/query\.ts").unwrap();
    assert!(
        res.blocking.iter().any(|f| {
            let m = f["message"].as_str().unwrap_or("");
            classify.is_match(m) && query.is_match(m)
        }),
        "{}",
        to_json(&json!(res.blocking))
    );
}

// A file moved with `git mv` (and touched, as a move usually is) read as every symbol in it removed: "main
// has calls of X that your change breaks" for the calls inside the moved file itself. The landing follows git's rename
// detection on the candidate: a symbol that the moved file still defines is moved, not removed, and the moved file's
// own calls of it are no break. An importer on main that still names the old path is.
#[test]
fn a_file_moved_with_git_mv_breaks_no_call_inside_itself() {
    let lib = "def helper(a, b):\n    return a + b\n\n\ndef total(xs):\n    out = 0\n    for x in xs:\n        out = helper(out, x)\n    return out\n\n\ndef twice(x):\n    return helper(x, x)\n";
    let ts = "export function scale(a: number, k: number): number {\n  return a * k;\n}\n\nexport function double(a: number): number {\n  return scale(a, 2);\n}\n\nexport function triple(a: number): number {\n  return scale(a, 3);\n}\n";
    for (old, new, text) in [("pkg/old_lib.py", "pkg/core/lib.py", lib), ("src/math.ts", "src/util/math.ts", ts)] {
        let sb = Sandbox::with(RepoOptions::new().files(&[(old, text), ("README.md", "# demo\n")]).workspaces(&["a"]));
        let policy = json!({"version": 1, "landing": {"scope": "whole"}, "automation": {"boundaries": "manual", "landing": "manual", "sync": "advise"}});
        fs::write(sb.store_path().parent().unwrap().join("policy.json"), to_json(&policy)).unwrap();
        // main changes the file where it was: a new function in it that calls one of its own (git's merge follows the
        // move and brings it to the new path).
        let more = if old.ends_with(".py") { "\n\ndef thrice(x):\n    return helper(x, helper(x, x))\n" } else { "\nexport function quad(a: number): number {\n  return scale(a, 4);\n}\n" };
        sb.write_file(&sb.main, old, &format!("{text}{more}"));
        commit_all(&sb.main, "main: one more function");
        let wt = sb.wt("a");
        fs::create_dir_all(wt.join(new).parent().unwrap()).unwrap();
        git(&wt, &["mv", old, new]);
        // A move usually comes with a small edit: a comment at the top.
        let moved = format!("# moved\n{}", fs::read_to_string(wt.join(new)).unwrap()).replace("# moved\nexport", "// moved\nexport");
        fs::write(wt.join(new), moved).unwrap();
        commit_all(&wt, "move the module");
        let res = land(&sb, &wt, NO_ARGS);
        assert_eq!(res.result, land::LANDED, "{new}: {}", pretty(&res.raw));
        assert!(fs::read_to_string(sb.main.join(new)).unwrap().contains(if new.ends_with(".py") { "def thrice" } else { "function quad" }), "main's change followed the move");
    }
}
