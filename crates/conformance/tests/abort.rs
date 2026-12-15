//! Conformance: `mascc abort`. The work ends; its write locks and reservation are
//! released; the agents that read its unlanded changes (a Read of its file in its workspace, or a warning that showed it)
//! are warned at their next call, naming it. A look with `diff --uncommitted` is no read: it is not warned. (anomalies has the plain prepare / abort lifecycle and the abort of a peer whose code a
//! warning showed.)

use mascc_conformance::*;
use regex::Regex;

const FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a * 2\n"), ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n")];

/// Both agents start; bob changes foo's signature (not landed); alice, with open work, looks at it with diff
/// --uncommitted (no read).
fn look(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b"));
    alice.start();
    bob.start();
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    let peek = sb.mascc(&argv![cmd::PEEK, "foo"], sb.wt("a"));
    assert_eq!(peek.code, 0, "{}", peek.stderr);
    assert!(peek.stdout.contains("def foo(a, factor)"), "{}", peek.stdout);
    (alice, bob)
}

/// As [`look`], then alice reads bob's copy of the file inside his workspace: a read of his unlanded changes.
fn setup(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let (alice, bob) = look(sb);
    alice.read(sb.wt("b").join("src/app.py").s());
    (alice, bob)
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

// TS: 'ends the work, releases its locks, and warns the agent that read its unlanded changes, naming it'
#[test]
fn ends_the_work_releases_its_locks_and_warns_the_reader_naming_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let (alice, _bob) = setup(&sb);
    let out = sb.mascc(&argv![cmd::DROP, "--reason", "gave up"], sb.wt("b"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    let line = re(r"(?m)^txn #(\d+) aborted; write locks released; warned the agents of 1 work that read its unlanded changes \(txn #\d+\)$");
    assert!(line.is_match(&out.stdout), "{}", out.stdout);
    let bob_txn = re(r"txn #(\d+) aborted").captures(&out.stdout).unwrap()[1].to_string();
    let ctx = alice.read("src/util.py").context;
    let named = format!(
        r"txn #{bob_txn}, agent bob \(workspace wt-b, branch b\), was aborted: its unlanded work will never land\. You read its uncommitted changes: [^\n]*src/app\.py"
    );
    assert!(re(&named).is_match(&ctx), "{ctx}");
    assert!(ctx.contains("Don't build on it"), "{ctx}");
    assert!(!ctx.contains("changed the signature of foo"), "bob's undelivered warning about his aborted change is withdrawn: {ctx}");
    // The work is no longer open: a second abort finds nothing (exit 2, as prepare: spec/gaps.md "CLI exit codes").
    assert_eq!(sb.mascc(cmd::DROP, sb.wt("b")).code, 2);
}

#[test]
fn a_look_alone_is_no_read_its_agent_is_not_warned_of_the_abort() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let (alice, _bob) = look(&sb);
    let j = sb.json(cmd::DROP, sb.wt("b"));
    assert!(j["readersWarned"].as_array().unwrap().is_empty(), "{j}");
    let ctx = alice.read("src/util.py").context;
    assert!(!ctx.contains("You read its uncommitted changes"), "{ctx}");
}

// TS: 'a reader whose code uses the aborted version is told so (high), once'
#[test]
fn a_reader_whose_code_uses_the_aborted_version_is_told_so_once() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let (alice, _bob) = setup(&sb);
    // alice writes code that uses bob's new parameter: a dependency on his unlanded foo.
    alice.edit("src/util.py", "return foo(x) * 4", "return foo(x, 2) * 4");
    let j = sb.json(cmd::DROP, sb.wt("b"));
    assert_eq!(j["readersWarned"].as_array().unwrap().len(), 1);
    assert!(j["warnings"].as_i64().unwrap() >= 1);
    let ctx = alice.read("src/util.py").context;
    let uses = re(r"(?s)\[high\].*was aborted.*Your code uses its version of foo: change it to work with the integration branch's version");
    assert!(uses.is_match(&ctx), "{ctx}");
    assert!(!ctx.contains("dropped its change to foo"), "the dependency warning is not repeated: {ctx}");
}

// TS: 'wrong usage exits 2'
#[test]
fn wrong_usage_exits_2() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    assert_eq!(sb.mascc(&argv![cmd::DROP, "--redo", "--release"], sb.wt("b")).code, 2);
    assert_eq!(sb.mascc(&argv![cmd::DROP, "--bogus"], sb.wt("b")).code, 2);
    let unknown = sb.mascc(&argv![cmd::DROP, "--txn", "999"], sb.wt("b"));
    assert_eq!(unknown.code, 2);
    assert!(re(r"(?m)^mascc abort: no open work with id 999$").is_match(&unknown.stderr), "{}", unknown.stderr);
    let none = sb.mascc(cmd::DROP, sb.wt("b"));
    assert_eq!(none.code, 2);
    assert!(re(r"(?m)^mascc abort: no open work in this workspace$").is_match(&none.stderr), "{}", none.stderr);
}
