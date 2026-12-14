//! Conformance: files git ignores in the workspace they belong to (build output: target/, node_modules/, dist/) are
//! nobody's uncommitted work. Reading (or searching) them in another workspace is not an isolation violation, and two
//! works writing and reading them in their own workspaces get no stale read and no write-write, live or in `check`.
//! A tracked file there (also one under an ignored directory, added with `git add -f`) is still another agent's
//! uncommitted work. Seen in the user's own sessions: "you accessed core/target in workspace st-ready,
//! another agent's uncommitted work", cargo's build directory.

use std::fs;
use std::path::Path;

use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    (".gitignore", "target/\nnode_modules/\n*.log\n"),
    ("src/app.py", "def foo(a):\n    return a * 2\n"),
    ("README.md", "# demo\n"),
];

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

/// The `check --json` findings of the work in `wt`.
fn findings(sb: &Sandbox, wt: &Path) -> Vec<Value> {
    let r = sb.json_codes(cmd::CHECK, wt, &[0, 1]);
    let mine: Vec<Value> = r["transactions"].as_array().unwrap().iter().filter(|t| t["txn"]["workspace_root"] == wt.s()).cloned().collect();
    assert_eq!(mine.len(), 1, "one txn for {}: {}", wt.display(), to_json(&r));
    mine[0]["findings"].as_array().cloned().unwrap_or_default()
}

fn cross(fs: &[Value]) -> Vec<String> {
    let mut v: Vec<String> = fs
        .iter()
        .filter(|f| f["violation"] == "cross_workspace")
        .map(|f| format!("{} {}", f["path"].as_str().unwrap_or("-"), f["severity"].as_str().unwrap_or("-")))
        .collect();
    v.sort();
    v
}

fn read_abs(a: &ClaudeAgent, file: &Path) -> CallResult {
    a.call("Read", json!({"file_path": file.s()}), || json!({"type": "text", "file": {"filePath": file.s(), "content": ""}}))
}

/// Notifications (kind, path) queued for a session.
fn notes(sb: &Sandbox, session: &str) -> Vec<String> {
    sb.sql("SELECT kind, path FROM notification WHERE recipient_session = ? ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| format!("{} {}", n["kind"].as_str().unwrap_or("-"), n["path"].as_str().unwrap_or("-")))
        .collect()
}

#[test]
fn reading_another_workspace_s_ignored_build_output_is_not_a_violation() {
    let sb = sandbox();
    let other = sb.wt("b");
    for (rel, text) in [("core/target/debug/build.log", "built\n"), ("core/target/debug/deps/x.d", "x\n"), ("node_modules/left-pad/index.js", "//\n"), ("core/target/KEEP.md", "# kept\n")] {
        fs::create_dir_all(other.join(rel).parent().unwrap()).unwrap();
        fs::write(other.join(rel), text).unwrap();
    }
    // A file under the ignored directory that the other work tracks (git add -f): its uncommitted work after all.
    git(&other, &["add", "-f", "core/target/KEEP.md"]);
    git(&other, &["commit", "-q", "-m", "b: keep"]);
    fs::write(other.join("core/target/KEEP.md"), "# kept, changed\n").unwrap();
    let a = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    a.start();
    read_abs(&a, &other.join("core/target/debug/build.log"));
    read_abs(&a, &other.join("node_modules/left-pad/index.js"));
    a.call("Grep", json!({"pattern": "x", "path": other.join("core/target/debug").s()}), || {
        json!({"mode": "files_with_matches", "filenames": [other.join("core/target/debug/deps/x.d").s()], "numFiles": 1})
    });
    a.call("Glob", json!({"pattern": "**/*.d", "path": other.join("core/target/debug").s()}), || {
        json!({"filenames": [other.join("core/target/debug/deps/x.d").s()], "durationMs": 1, "numFiles": 1, "truncated": false})
    });
    // Tracked files there are still another agent's uncommitted work, and so is a search of a directory that has one.
    read_abs(&a, &other.join("src/app.py"));
    read_abs(&a, &other.join("core/target/KEEP.md"));
    assert_eq!(cross(&findings(&sb, &sb.wt("a"))), ["core/target/KEEP.md medium", "src/app.py medium"]);
    a.call("Grep", json!({"pattern": "kept", "path": other.join("core/target").s()}), || {
        json!({"mode": "files_with_matches", "filenames": [other.join("core/target/KEEP.md").s()], "numFiles": 1})
    });
    assert_eq!(cross(&findings(&sb, &sb.wt("a"))), ["- medium", "core/target/KEEP.md medium", "src/app.py medium"]);
}

#[test]
fn a_write_to_another_workspace_s_ignored_file_warns_and_never_blocks() {
    let sb = sandbox();
    let a = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    a.start();
    let log = sb.wt("b").join("core/target/out.log");
    a.call("Write", json!({"file_path": log.s(), "content": "x\n"}), || {
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "x\n").unwrap();
        json!({"type": "create", "filePath": log.s(), "content": "x\n", "structuredPatch": []})
    });
    let readme = sb.wt("b").join("README.md");
    a.call("Write", json!({"file_path": readme.s(), "content": "# b\n"}), || {
        fs::write(&readme, "# b\n").unwrap();
        json!({"type": "update", "filePath": readme.s(), "content": "# b\n", "structuredPatch": []})
    });
    assert_eq!(cross(&findings(&sb, &sb.wt("a"))), ["README.md high", "core/target/out.log low"]);
}

#[test]
fn ignored_files_written_and_read_in_two_workspaces_are_no_stale_read_and_no_ww() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    // Both build: each writes its own copy of the build output, and reads it back.
    bob.write("target/debug/out.txt", "bob's build\n");
    bob.read("target/debug/out.txt");
    alice.write("target/debug/out.txt", "alice's build\n");
    alice.read("target/debug/out.txt");
    bob.write("target/debug/out.txt", "bob's build 2\n");
    alice.write("build.log", "log\n");
    bob.write("build.log", "log\n");
    bob.read("build.log");
    alice.read("build.log");
    // One installs a package; the other reads its own copy of it.
    bob.write("node_modules/pkg/index.js", "module.exports = 2;\n");
    fs::create_dir_all(sb.wt("a").join("node_modules/pkg")).unwrap();
    fs::write(sb.wt("a").join("node_modules/pkg/index.js"), "module.exports = 1;\n").unwrap();
    alice.read("node_modules/pkg/index.js");
    assert_eq!(notes(&sb, "alice"), Vec::<String>::new());
    assert_eq!(notes(&sb, "bob"), Vec::<String>::new());
    for wt in [sb.wt("a"), sb.wt("b")] {
        let fs = findings(&sb, &wt);
        let about: Vec<&Value> = fs.iter().filter(|f| f["kind"] == finding::STALE_READ || f["kind"] == finding::WW).collect();
        assert!(about.is_empty(), "{}", to_json(&Value::Array(fs.clone())));
    }
    // A tracked file still is.
    alice.write("README.md", "# alice\n");
    bob.read("README.md");
    bob.write("README.md", "# bob\n");
    assert!(notes(&sb, "bob").iter().any(|n| n == "stale_read README.md" || n == "ww README.md"), "{:?}", notes(&sb, "bob"));
    assert!(notes(&sb, "alice").iter().any(|n| n == "ww README.md"), "{:?}", notes(&sb, "alice"));
}
