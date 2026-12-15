//! Conformance: name resolution. A use of a name counts as a use of symbol S only when it
//! resolves to S (the same file's own definition, an import of S's module, a member through self or a receiver known to
//! be S's class). The rules that decide "your code uses S" end to end: dirty reads after `diff --uncommitted`, and write
//! skew in `check --json`. The false positives seen in real use.

use std::fs;
use std::path::Path;

use mascc_conformance::scenario::{check, commit_all, land, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

const GEOMETRY: &str =
    "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";

fn v2() -> String {
    GEOMETRY.replacen(
        "def area(width, height):\n    return width * height",
        "def area(width, height, unit):\n    return (width * height, unit)",
        1,
    )
}

/// The agent reads the peer's copy of src/geometry.py inside the peer's workspace (wt-a): a read of its unlanded changes.
/// (A look with `mascc diff --uncommitted` is no dependency: diff.rs.)
fn read_theirs(agent: &ClaudeAgent) {
    agent.read(agent.sb.wt("a").join("src/geometry.py").s());
}

fn deps(sb: &Sandbox) -> Vec<Value> {
    sb.sql("SELECT symbol FROM peek_dep", &[])
}

// ---------------------------------------------------------------- dirty reads: editing the same definition, a local
// helper, a string are not uses of the peer's version

// TS: 'both works edit area: a write-write overlap, not a dependency; the landing does not wait'
#[test]
fn dirty_reads_both_works_edit_area_a_write_write_overlap_not_a_dependency() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY)]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob); // bob read alice's area
    // bob edits its own area (the same definition), adds a local helper named area in a test, and runs `area` by name.
    bob.edit("src/geometry.py", "    return width * height", "    # bob: square units\n    return width * height");
    bob.write(
        "tests/test_geo.py",
        "import subprocess\n\n\ndef area(w):\n    return w * w\n\n\ndef test_it():\n    assert area(2) == 4\n    subprocess.run([\"geo\", \"area\"])\n",
    );
    assert_eq!(deps(&sb), Vec::<Value>::new(), "no dependency on the area bob looked at");
    commit_all(sb.wt("b"), "bob: area comment");
    let landed = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(landed.result, land::LANDED, "{}", to_json(&landed.raw));
}

// TS: 'a call that resolves to the area bob looked at and fits only its form still depends on it and waits'
#[test]
fn dirty_reads_a_call_that_resolves_to_the_area_bob_looked_at_still_depends_on_it_and_waits() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY)]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob);
    bob.write("src/report.py", "from geometry import area\n\n\ndef summary():\n    return area(2, 3, \"m\")[0]\n");
    assert_eq!(deps(&sb).iter().map(|d| d["symbol"].clone()).collect::<Vec<_>>(), vec![json!("area")]);
    commit_all(sb.wt("b"), "report");
    let waiting = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(waiting.result, land::DEFERRED, "{}", to_json(&waiting.raw));
}

// ---------------------------------------------------------------- write skew, both directions, through `mascc check`

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "class Store:\n    def db(self, key):\n        return key\n\n\ndef foo(a):\n    return a * 2\n"),
    ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n"),
];

/// Commit a workspace's work and merge its branch into main with plain git (no landing).
fn integrate(sb: &Sandbox, wt: &Path, branch: &str) {
    commit_all(wt, &format!("{branch} work"));
    git(&sb.main, &["merge", "-q", "--no-edit", branch]);
}

/// The write_skew findings of the work in `cwd` that are not about its own change breaking others (direction outgoing).
fn skew(sb: &Sandbox, cwd: &Path) -> Vec<Value> {
    check(sb, cwd, NO_ARGS).into_iter().filter(|x| x["kind"] == finding::WRITE_SKEW && x["direction"] != "outgoing").collect()
}

fn symbols(list: &[Value]) -> Vec<Value> {
    list.iter().map(|f| f["symbols"].clone()).collect()
}

// TS: 'a local function, a parameter and a local variable named like it are not uses; an import of it is'
#[test]
fn write_skew_a_local_function_a_parameter_and_a_local_variable_named_like_it_are_not_uses() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.edit(
        "src/util.py",
        "def triple(x):\n    return foo(x) * 3\n",
        "def triple(x):\n    return foo(x) * 3\n\n\ndef local(foo):\n    return foo(1)\n\n\ndef helper():\n    foo = len\n    return foo(\"ab\")\n",
    );
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    integrate(&sb, &sb.wt("b"), "b");
    assert_eq!(skew(&sb, &sb.wt("a")), Vec::<Value>::new(), "parameter and local variable named foo");
    alice.edit("src/util.py", "def helper():", "def calls():\n    return foo(2)\n\n\ndef helper():");
    assert_eq!(symbols(&skew(&sb, &sb.wt("a"))), vec![json!(["foo (signature)"])], "a call of app's foo");
}

// TS: 'a class member: a local variable named db is not Store.db'
#[test]
fn write_skew_a_class_member_a_local_variable_named_db_is_not_store_db() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.edit("src/util.py", "def triple(x):", "def connect():\n    db = {}\n    return db.get(\"k\")\n\n\ndef triple(x):");
    bob.edit("src/app.py", "def db(self, key):", "def db(self, key, default):");
    integrate(&sb, &sb.wt("b"), "b");
    assert_eq!(skew(&sb, &sb.wt("a")), Vec::<Value>::new(), "a local variable named db");
    alice.edit("src/util.py", "def connect():", "def fetch(store: \"Store\"):\n    return 1\n\n\ndef connect():");
    assert_eq!(skew(&sb, &sb.wt("a")), Vec::<Value>::new(), "still no use of Store.db");
}

// TS: 'reverse direction: a peer adding a same-named local is not a new use of the symbol I changed'
#[test]
fn write_skew_reverse_direction_a_peer_adding_a_same_named_local_is_not_a_new_use() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x, 1) * 3");
    // bob adds a file with its own foo, and calls it (plain git: no hook sees it).
    fs::write(sb.wt("b").join("src/other.py"), "def foo(a):\n    return a\n\n\nprint(foo(1))\n").unwrap();
    integrate(&sb, &sb.wt("b"), "b");
    assert_eq!(skew(&sb, &sb.wt("a")), Vec::<Value>::new());
    fs::write(sb.wt("b").join("src/more.py"), "from app import foo\n\nprint(foo(1))\n").unwrap();
    integrate(&sb, &sb.wt("b"), "b");
    assert_eq!(symbols(&skew(&sb, &sb.wt("a"))), vec![json!(["foo (signature)"])], "bob's new call of app's foo");
}
