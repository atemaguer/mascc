//! Conformance: a repaired landing is credited. After the peer lands, what the agent's code must
//! agree with is main's version, and the agent's writes after it observed that version (a merge or rebase that brought
//! it in, a read of the file). The version a warning or `mascc diff --uncommitted` showed it earlier no longer counts
//! once that observation supersedes it. Replays of the November 8 Claude benchmark
//! (`--revise 0.5`), through the hook:
//! - warn+peek seed 1, t0: built on the pair h1 a warning showed; t4 revised h1 to a dict and landed. The first landing
//!   is rightly rejected (the calls still use the pair); after a merge of main and a rewrite of the calls it must land.
//! - warn+check seed 1, t2 (no peek): built on h0's new parameter from a warning; after the disruptor landed, a merge of
//!   main and a rewrite of the calls must land too (it was rejected as a read from before a refresh).

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use mascc_conformance::scenario::{commit_all, land as land_json, LandResult, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const H1: &str = "def h1(x):\n    return x + 9\n";
const H1_PAIR: &str = "def h1(x):\n    value = x + 9\n    return (value, x)\n";
const H1_DICT: &str = "def h1(x):\n    value = x + 9\n    return {\"value\": value, \"x\": x}\n";
const H0: &str = "# helper h0\n\n\ndef h0(x):\n    return x + 7\n";
const H0_SCALE: &str = "# helper h0\n\n\ndef h0(x, scale):\n    return (x + 7) * scale\n";
const H0_FACTOR: &str = "# helper h0\n\n\ndef h0(x, factor):\n    return (x + 7) * factor\n";

fn module(n: u32, h: &str, call: &str) -> String {
    format!("# module m{n}\nfrom pkg import {h}\n\n\ndef f{n}_0(x):\n    return {call} + 3\n\n\ndef f{n}_1(x):\n    return x + 4\n")
}

fn files() -> Vec<(String, String)> {
    vec![
        ("pkg/__init__.py".into(), String::new()),
        ("pkg/h0.py".into(), H0.into()),
        ("pkg/h1.py".into(), H1.into()),
        ("pkg/m0.py".into(), module(0, "h1", "h1.h1(x)")),
        ("pkg/m1.py".into(), module(1, "h1", "h1.h1(x)")),
        ("pkg/m10.py".into(), module(10, "h0", "h0.h0(x)")),
        ("pkg/m11.py".into(), module(11, "h0", "h0.h0(x)")),
    ]
}

/// A sandbox with the benchmark's local policy (policy.json in the state directory).
fn sandbox(peek: bool) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&files()));
    let policy = json!({
        "version": 1, "warn": {"enabled": true, "max_per_delivery": 10, "uncommitted": peek}, "default_action": "warn",
        "landing": {"reads": "read-committed", "contention": {"starvation_after": 0, "max_wait": "10m"}, "scope": "whole"},
        "automation": {"boundaries": "manual", "landing": "manual"},
    });
    std::fs::write(sb.store_path().parent().unwrap().join("policy.json"), to_json(&policy)).unwrap();
    sb
}

/// One agent's tools, through the hook: what each call delivered is kept in `notes`.
struct Agent<'a> {
    a: ClaudeAgent<'a>,
    wt: PathBuf,
    notes: RefCell<Vec<String>>,
}

impl<'a> Agent<'a> {
    fn new(sb: &'a Sandbox, session: &str, wt: PathBuf) -> Self {
        Agent { a: ClaudeAgent::new(sb, session, &wt), wt, notes: RefCell::new(Vec::new()) }
    }
    fn keep(&self, c: CallResult) {
        let mut notes = self.notes.borrow_mut();
        for h in std::iter::once(&c.pre).chain(c.post.as_ref()) {
            if !h.context.is_empty() {
                notes.push(h.context.clone());
            }
        }
    }
    fn read(&self, rel: &str) {
        self.keep(self.a.read(rel));
    }
    fn edit(&self, rel: &str, from: &str, to: &str) {
        self.keep(self.a.edit(rel, from, to));
    }
    fn bash(&self, command: &str, act: impl FnOnce() -> String) -> String {
        let mut out = String::new();
        let c = self.a.bash(command, || {
            out = act();
            out.clone()
        });
        self.keep(c);
        out
    }
    fn merge(&self) -> String {
        self.bash("git merge --autostash main", || git(&self.wt, &["merge", "-q", "--autostash", "main"]))
    }
    fn commit(&self, msg: &str) {
        commit_all(&self.wt, msg);
    }
    fn noted(&self, pattern: &str) -> bool {
        let re = Regex::new(pattern).unwrap();
        self.notes.borrow().iter().any(|n| re.is_match(n))
    }
    fn all_notes(&self) -> String {
        self.notes.borrow().join("\n---\n")
    }
}

fn land(sb: &Sandbox, cwd: PathBuf) -> LandResult {
    land_json(sb, cwd, NO_ARGS)
}

fn show(x: &Value) -> String {
    serde_json::to_string_pretty(x).unwrap_or_default()
}

fn show_res(r: &LandResult) -> String {
    show(&json!({"result": r.result, "reason": r.reason, "blocking": r.blocking}))
}

fn show_blocking(r: &LandResult) -> String {
    show(&json!(r.blocking))
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// The feature's new function in module n, calling the helper with `call`.
fn feat(n: u32, call: &str) -> String {
    format!("\n\ndef feat0_{n}(x):\n    return {call} * 2 + 5\n")
}

fn feat2(n: u32, call: &str) -> String {
    format!("\n\ndef feat2_{n}(x):\n    return {call} * 2 + 6\n")
}

/// warn+peek seed 1, t0: built on the version a warning showed; the peer revised it and landed.
mod warn_peek_seed_1_t0 {
    use super::*;

    #[derive(PartialEq, Clone, Copy)]
    pub enum How {
        Warning,
        Command,
    }

    /// Steps up to the first landing: the dependency, the wait, t4's revision and landing. Returns t0's tools.
    fn up_to_first_landing<'a>(sb: &'a Sandbox, how: How) -> Agent<'a> {
        let t0 = Agent::new(sb, "cc-t0", sb.wt("a"));
        let t4 = Agent::new(sb, "cc-t4", sb.wt("b"));
        t0.read("pkg/h1.py");
        t0.read("pkg/m0.py");
        t4.read("pkg/h1.py");
        t4.edit("pkg/h1.py", H1, H1_PAIR);
        t4.edit("pkg/m0.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
        t4.edit("pkg/m1.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
        sleep(5);
        // The warning shows the pair: t0 builds on it (an implicit peek, then a dependency).
        t0.read("pkg/m1.py");
        assert!(t0.noted(r"Returns: `return \(value, x\)`"), "{}", t0.all_notes());
        if how == How::Command {
            let out = t0.bash("mascc diff --uncommitted h1", || sb.mascc(&argv![cmd::PEEK, "h1"], sb.wt("a")).stdout);
            assert!(out.contains("return (value, x)"), "{out}");
        }
        for n in [0, 1] {
            t0.edit(&format!("pkg/m{n}.py"), "    return x + 4\n", &format!("    return x + 4\n{}", feat(n, "h1.h1(x)[0]")));
        }
        t0.commit("feat0");
        let first = land(sb, sb.wt("a"));
        assert_eq!(first.result, land::DEFERRED, "{}", show_res(&first));
        // t4 revises h1 (--revise) and lands; t0 doesn't follow the revision.
        sleep(5);
        t4.edit("pkg/h1.py", H1_PAIR, H1_DICT);
        for n in [0, 1] {
            t4.edit(&format!("pkg/m{n}.py"), "h1.h1(x)[0] + 3", "h1.h1(x)[\"value\"] + 3");
        }
        t4.commit("h1: dict");
        assert_eq!(land(sb, sb.wt("b")).result, land::LANDED);
        t0
    }

    // TS: 'the first landing after the peer landed is rejected: the code still uses the version shown'
    #[test]
    fn the_first_landing_after_the_peer_landed_is_rejected_the_code_still_uses_the_version_shown() {
        let sb = sandbox(true);
        let _t0 = up_to_first_landing(&sb, How::Warning);
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::REJECTED, "{}", show_res(&res));
        let f = res.blocking.iter().find(|x| x["kind"] == finding::STALE_READ && x["path"] == "pkg/h1.py");
        assert!(f.is_some(), "{}", show_blocking(&res));
    }

    fn merges_and_rewrites(reread: bool, how: How) {
        let sb = sandbox(true);
        let t0 = up_to_first_landing(&sb, how);
        let first = land(&sb, sb.wt("a"));
        assert_eq!(first.result, land::REJECTED);
        let symbols: Vec<Value> =
            first.blocking.iter().flat_map(|x| x["symbols"].as_array().cloned().unwrap_or_default()).collect();
        // A later look with mascc diff --uncommitted is no read: the dependency stays the warning's.
        assert_eq!(symbols, vec![json!("h1 (warning)")]);
        sleep(5);
        t0.merge();
        if reread {
            t0.read("pkg/h1.py");
        }
        sleep(5);
        for n in [0, 1] {
            t0.edit(&format!("pkg/m{n}.py"), "return h1.h1(x)[0] * 2 + 5", "return h1.h1(x)[\"value\"] * 2 + 5");
        }
        t0.commit("feat0: h1 returns a dict");
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::LANDED, "{}", show_res(&res));
    }

    // TS: 'then t0 merges main and rewrites its calls: it lands'
    #[test]
    fn then_t0_merges_main_and_rewrites_its_calls_it_lands() {
        merges_and_rewrites(false, How::Warning);
    }

    // TS: 'then t0 merges main, re-reads h1 and rewrites its calls: it lands'
    #[test]
    fn then_t0_merges_main_re_reads_h1_and_rewrites_its_calls_it_lands() {
        merges_and_rewrites(true, How::Warning);
    }

    // TS: 'then t0 merges main and rewrites its calls: it lands (seen with mascc diff --uncommitted)'
    #[test]
    fn then_t0_merges_main_and_rewrites_its_calls_it_lands_seen_with_mascc_diff_uncommitted() {
        merges_and_rewrites(false, How::Command);
    }

    fn merge_still_rejected(fixed: &[u32]) {
        let sb = sandbox(true);
        let t0 = up_to_first_landing(&sb, How::Warning);
        assert_eq!(land(&sb, sb.wt("a")).result, land::REJECTED);
        sleep(5);
        t0.merge();
        t0.read("pkg/h1.py");
        sleep(5);
        for n in fixed {
            t0.edit(&format!("pkg/m{n}.py"), "return h1.h1(x)[0] * 2 + 5", "return h1.h1(x)[\"value\"] * 2 + 5");
        }
        // Something else, so there is a new commit to land.
        t0.edit("pkg/m0.py", "    return x + 4\n", "    return x + 4  # f0_1\n");
        t0.commit("feat0: more");
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::REJECTED, "{}", show_res(&res));
        assert!(
            res.blocking.iter().any(|x| x["kind"] == finding::STALE_READ
                && x["path"] == "pkg/h1.py"
                && x["message"].as_str().unwrap_or("").contains("landed a different h1")),
            "{}",
            show_blocking(&res)
        );
    }

    // TS: 'a merge without rewriting the calls: still rejected'
    #[test]
    fn a_merge_without_rewriting_the_calls_still_rejected() {
        merge_still_rejected(&[]);
    }

    // TS: 'a merge and a rewrite of one of the two calls: still rejected'
    #[test]
    fn a_merge_and_a_rewrite_of_one_of_the_two_calls_still_rejected() {
        merge_still_rejected(&[0]);
    }
}

/// warn+check seed 1, t2 (no peek): built on the helper a warning showed; the disruptor revised it and landed.
mod warn_check_seed_1_t2 {
    use super::*;

    /// Steps up to the first landing: t2 adapts to t3's first version, t3 revises h0 and lands. Returns t2's tools.
    fn up_to_first_landing(sb: &Sandbox) -> Agent<'_> {
        let t2 = Agent::new(sb, "cc-t2", sb.wt("a"));
        let t3 = Agent::new(sb, "cc-t3", sb.wt("b"));
        t2.read("pkg/h0.py");
        t2.read("pkg/m10.py");
        t3.read("pkg/h0.py");
        t3.edit("pkg/h0.py", H0, H0_SCALE);
        for n in [10, 11] {
            t3.edit(&format!("pkg/m{n}.py"), "h0.h0(x) + 3", "h0.h0(x, scale=1) + 3");
        }
        sleep(5);
        // The warning shows the new parameter; t2 looks at the helper again (its own copy, still the old one) and adapts.
        t2.read("pkg/m11.py");
        assert!(t2.noted(r"Now: `def h0\(x, scale\)`"), "{}", t2.all_notes());
        t2.read("pkg/h0.py");
        for n in [10, 11] {
            t2.edit(&format!("pkg/m{n}.py"), "    return x + 4\n", &format!("    return x + 4\n{}", feat2(n, "h0.h0(x, scale=1)")));
        }
        // t3 revises h0 (--revise: the parameter renamed) and lands.
        sleep(5);
        t3.edit("pkg/h0.py", H0_SCALE, H0_FACTOR);
        for n in [10, 11] {
            t3.edit(&format!("pkg/m{n}.py"), "h0.h0(x, scale=1) + 3", "h0.h0(x, factor=1) + 3");
        }
        // t2 is told, doesn't follow, and looks at its own (old) copy of the helper once more.
        sleep(5);
        t2.read("pkg/m10.py");
        assert!(t2.noted(r"Now: `def h0\(x, factor\)`"), "{}", t2.all_notes());
        t2.read("pkg/h0.py");
        t3.commit("h0: factor");
        assert_eq!(land(sb, sb.wt("b")).result, land::LANDED);
        t2.commit("feat2");
        t2
    }

    // TS: 'the first landing is rejected: the calls pass `scale`, which main no longer has'
    #[test]
    fn the_first_landing_is_rejected_the_calls_pass_scale_which_main_no_longer_has() {
        let sb = sandbox(false);
        let _t2 = up_to_first_landing(&sb);
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::REJECTED, "{}", show_res(&res));
        assert!(
            res.blocking.iter().any(|x| x["kind"] == finding::STALE_READ && x["path"] == "pkg/h0.py"),
            "{}",
            show_blocking(&res)
        );
    }

    fn merges_and_rewrites(reread: bool) {
        let sb = sandbox(false);
        let t2 = up_to_first_landing(&sb);
        assert_eq!(land(&sb, sb.wt("a")).result, land::REJECTED);
        sleep(5);
        t2.merge();
        if reread {
            t2.read("pkg/h0.py");
        }
        sleep(5);
        for n in [10, 11] {
            t2.edit(&format!("pkg/m{n}.py"), "return h0.h0(x, scale=1) * 2 + 6", "return h0.h0(x, factor=1) * 2 + 6");
        }
        t2.commit("feat2: factor");
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::LANDED, "{}", show_res(&res));
    }

    // TS: 'then t2 merges main and rewrites its calls: it lands'
    #[test]
    fn then_t2_merges_main_and_rewrites_its_calls_it_lands() {
        merges_and_rewrites(false);
    }

    // TS: 'then t2 merges main, re-reads h0 and rewrites its calls: it lands'
    #[test]
    fn then_t2_merges_main_re_reads_h0_and_rewrites_its_calls_it_lands() {
        merges_and_rewrites(true);
    }

    // TS: 'a merge without rewriting the calls: still rejected (they were written for the version before the revision)'
    #[test]
    fn a_merge_without_rewriting_the_calls_still_rejected_they_were_written_for_the_version_before_the_revision() {
        let sb = sandbox(false);
        let t2 = up_to_first_landing(&sb);
        assert_eq!(land(&sb, sb.wt("a")).result, land::REJECTED);
        sleep(5);
        t2.merge();
        sleep(5);
        t2.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4  # f10_1\n");
        t2.commit("feat2: more");
        let res = land(&sb, sb.wt("a"));
        assert_eq!(res.result, land::REJECTED, "{}", show_res(&res));
        assert!(
            res.blocking.iter().any(|x| x["kind"] == finding::STALE_READ && x["path"] == "pkg/h0.py"),
            "{}",
            show_blocking(&res)
        );
    }
}
