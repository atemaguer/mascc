//! A clone gets the warnings a git worktree gets for the same events (the kind changes how news
//! travels, not what it says). The same scenario runs twice, whatever `MASCC_TEST_WORKSPACE_KIND` says: once with two
//! git worktrees, once with two clones whose publish interval is long (a minute), so that every write of the scenario
//! is still unpublished when the next call is judged, as a write is for up to the interval (1 s by default) in
//! production. Each agent's warnings (severity and text) must be the same in both.
//!
//! The bench's gate runs in clones found the difference: with a write not yet published, the symbol
//! judgement of a pair could not read the writer's current copy and fell back to lines, so two agents changing
//! different functions of one file were both told "is also changing other lines of this file", which a worktree's
//! agents are not told.

use mascc_conformance::*;

const H0: &str = "def h0(x):\n    return x + 7\n";
const M10: &str = "from pkg import h0\n\n\ndef f10_0(x):\n    return h0.h0(x) + 2\n\n\ndef f10_1(x):\n    return x + 9\n";
const M11: &str = "from pkg import h0\n\n\ndef f11_0(x):\n    return h0.h0(x) + 3\n\n\ndef f11_1(x):\n    return x + 4\n";

/// Each agent's warnings, in the order delivered.
#[derive(Debug, Default, PartialEq)]
struct Told {
    alice: Vec<String>,
    bob: Vec<String>,
}

/// Which agent's tools the scenario uses.
#[derive(Clone, Copy, PartialEq)]
enum Tools {
    Claude,
    Codex,
}

/// The scenario, in workspaces `a` (alice) and `b` (bob), git worktrees or clones: bob changes h0's signature and its
/// calls (the disruptor), alice adds a feature to the same modules (other functions) and reads h0.
fn scenario(clones: bool, tools: Tools) -> Told {
    let files: &[(&str, &str)] = &[("pkg/__init__.py", ""), ("pkg/h0.py", H0), ("pkg/m10.py", M10), ("pkg/m11.py", M11)];
    let sb = Sandbox::with(RepoOptions::new().files(files).workspaces(&[]));
    if clones {
        sb.set_env(env::TEST_PUBLISH_INTERVAL_MS, "60000");
        sb.add_clone_from("a", "main");
        sb.add_clone_from("b", "main");
        assert!(sb.is_clone("a") && sb.is_clone("b"));
    } else {
        sb.add_worktree_from("a", "main");
        sb.add_worktree_from("b", "main");
        assert!(!sb.is_clone("a") && !sb.is_clone("b"));
    }
    let (ca, cb) = (ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice"), ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob"));
    let (xa, xb) = (CodexAgent::new(&sb, "sess-alice", sb.wt("a")), CodexAgent::new(&sb, "sess-bob", sb.wt("b")));
    let read = |alice: bool, rel: &str| match (tools, alice) {
        (Tools::Claude, true) => ca.read(rel),
        (Tools::Claude, false) => cb.read(rel),
        (Tools::Codex, true) => xa.cat(rel),
        (Tools::Codex, false) => xb.cat(rel),
    };
    let edit = |alice: bool, rel: &str, old: &str, new: &str| match (tools, alice) {
        (Tools::Claude, true) => ca.edit(rel, old, new),
        (Tools::Claude, false) => cb.edit(rel, old, new),
        (Tools::Codex, true) => xa.patch(rel, old, new),
        (Tools::Codex, false) => xb.patch(rel, old, new),
    };
    let mut told = Told::default();
    let mut take = |alice: bool, r: CallResult| {
        let items = warning_items(&r.context);
        if alice { told.alice.extend(items) } else { told.bob.extend(items) }
    };
    let (alice, bob) = (true, false);
    take(alice, read(alice, "pkg/m10.py"));
    take(bob, read(bob, "pkg/h0.py"));
    take(bob, read(bob, "pkg/m10.py"));
    take(alice, edit(alice, "pkg/m10.py", "    return x + 9\n", "    return x + 9\n\n\ndef feat10(x):\n    return f10_1(x) * 2\n"));
    take(bob, edit(bob, "pkg/h0.py", "def h0(x):\n    return x + 7", "def h0(x, scale):\n    return (x + 7) * scale"));
    take(bob, edit(bob, "pkg/m10.py", "    return h0.h0(x) + 2", "    return h0.h0(x, 1) + 2"));
    take(alice, read(alice, "pkg/m11.py"));
    take(bob, read(bob, "pkg/m11.py"));
    take(bob, edit(bob, "pkg/m11.py", "    return h0.h0(x) + 3", "    return h0.h0(x, 1) + 3"));
    take(alice, edit(alice, "pkg/m11.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat11(x):\n    return f11_1(x) * 2\n"));
    take(alice, read(alice, "pkg/h0.py"));
    take(alice, read(alice, "pkg/m10.py"));
    told
}

#[test]
fn a_clone_is_told_what_a_worktree_is_told_for_the_same_events() {
    let worktrees = scenario(false, Tools::Claude);
    let clones = scenario(true, Tools::Claude);
    assert!(worktrees.alice.iter().any(|w| w.contains("changed the signature of h0")), "the scenario warns alice by symbols: {worktrees:#?}");
    assert_eq!(clones, worktrees, "clones (left) and worktrees (right)");
}

#[test]
fn a_codex_agent_in_a_clone_is_told_what_one_in_a_worktree_is_told() {
    let worktrees = scenario(false, Tools::Codex);
    let clones = scenario(true, Tools::Codex);
    assert!(!worktrees.alice.is_empty(), "the scenario warns alice: {worktrees:#?}");
    assert_eq!(clones, worktrees, "clones (left) and worktrees (right)");
}
