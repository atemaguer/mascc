//! Conformance: two false positives of the landing check, both seen on Python, in their exact shapes.
//! - A re-export (`from ._events import EVENT_KINDS, ...` in a package's `__init__.py`) of a constant whose value main
//!   changed was blocked (read_version_mismatch): an import depends on the name, not on its value.
//! - A landing that changed a multi-line signature whose first line ends in a comment
//!   (`def event_filter(filter=None, *, channels=(),  # noqa: A002`) was rejected for main's call that passes `threads=`,
//!   a parameter the signature still had (write_skew, outgoing): the comment swallowed the parameters after it. The same
//!   with a `//` comment in a TypeScript signature.

use mascc_conformance::scenario::{commit_all, land, LandResult, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

fn show(res: &LandResult) -> String {
    serde_json::to_string_pretty(&res.raw).unwrap()
}

// ---------------------------------------------------------------- a re-export of a changed constant

const EVENTS: &str = "EVENT_KINDS = (\"item\", \"task\")\n\n\nclass EventStream:\n    pass\n\n\nclass AsyncEventStream:\n    pass\n\n\ndef event_json(e):\n    return e\n";
const ADD_KIND: (&str, &str) = ("EVENT_KINDS = (\"item\", \"task\")", "EVENT_KINDS = (\"item\", \"task\", \"target-moved\")");

/// Alice reads pkg/_events.py and writes `lines` into pkg/__init__.py; bob adds a kind to EVENT_KINDS and lands first.
fn reexport_race(lines: &str) -> LandResult {
    let sb = Sandbox::with(RepoOptions::new().files(&[("pkg/__init__.py", "\"\"\"The package.\"\"\"\n"), ("pkg/_events.py", EVENTS), ("README.md", "# demo\n")]));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/_events.py");
    alice.write("pkg/__init__.py", &format!("\"\"\"The package.\"\"\"\n{lines}"));
    commit_all(sb.wt("a"), "alice: re-export the events");
    bob.read("pkg/_events.py");
    bob.edit("pkg/_events.py", ADD_KIND.0, ADD_KIND.1);
    commit_all(sb.wt("b"), "bob: a kind");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    land(&sb, sb.wt("a"), NO_ARGS)
}

#[test]
fn a_re_export_of_a_constant_whose_value_main_changed_lands() {
    let res = reexport_race("from ._events import EVENT_KINDS, AsyncEventStream, EventStream, event_json\n");
    assert_eq!(json!([res.code, res.result, res.blocking]), json!([land::exit::LANDED, land::LANDED, []]), "{}", show(&res));
}

#[test]
fn a_re_export_over_several_lines_inside_a_type_checking_block_lands() {
    let res = reexport_race(
        "from typing import TYPE_CHECKING\n\nif TYPE_CHECKING:\n    from ._events import (\n        EVENT_KINDS,\n        EventStream,\n    )\n",
    );
    assert_eq!(json!([res.code, res.result, res.blocking]), json!([land::exit::LANDED, land::LANDED, []]), "{}", show(&res));
}

#[test]
fn a_line_that_uses_the_changed_value_is_still_checked() {
    let res = reexport_race("from ._events import EVENT_KINDS\n\nKIND_COUNT = len(EVENT_KINDS)\n");
    let f: Vec<&Value> = res.blocking.iter().filter(|x| x["kind"] == finding::READ_VERSION_MISMATCH).collect();
    assert_eq!(f.len(), 1, "{}", show(&res));
    assert!(f[0]["message"].as_str().unwrap().contains("KIND_COUNT = len(EVENT_KINDS)"), "{}", show(&res));
}

// ---------------------------------------------------------------- a comment on a multi-line signature's first line

const FILTER: &str = "def event_filter(filter=None, *, channels=(),  # noqa: A002\n                 threads=(), kinds=()):\n    return (filter, channels, threads, kinds)\n";

/// Bob adds a call that passes `threads=` and lands first; alice then changes event_filter's signature as given.
fn signature_race(files: &[(&str, &str)], caller: (&str, &str), edit: (&str, &str, &str)) -> LandResult {
    let mut all = files.to_vec();
    all.push(("README.md", "# demo\n"));
    let sb = Sandbox::with(RepoOptions::new().files(&all));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    bob.write(caller.0, caller.1);
    commit_all(sb.wt("b"), "bob: a caller");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    alice.read(edit.0);
    alice.edit(edit.0, edit.1, edit.2);
    commit_all(sb.wt("a"), "alice: the signature");
    land(&sb, sb.wt("a"), NO_ARGS)
}

const PY_CALLER: (&str, &str) = ("pkg/use.py", "from pkg.events import event_filter\n\n\ndef mine():\n    return event_filter(threads=(\"t1\",))\n");

fn py_race(to: &str) -> LandResult {
    signature_race(&[("pkg/__init__.py", ""), ("pkg/events.py", FILTER)], PY_CALLER, ("pkg/events.py", "threads=(), kinds=()):", to))
}

#[test]
fn a_parameter_added_to_a_multi_line_signature_with_a_trailing_comment_lands() {
    let res = py_race("threads=(), kinds=(), since=None):");
    assert_eq!(json!([res.code, res.result, res.blocking]), json!([land::exit::LANDED, land::LANDED, []]), "{}", show(&res));
}

#[test]
fn the_parameter_removed_from_a_multi_line_signature_with_a_trailing_comment_is_rejected() {
    let res = py_race("kinds=()):");
    assert_eq!(json!([res.code, res.result]), json!([land::exit::REJECTED, land::REJECTED]), "{}", show(&res));
    let f = res.blocking.iter().find(|x| x["kind"] == finding::WRITE_SKEW && x["path"] == "pkg/events.py").unwrap_or_else(|| panic!("{}", show(&res)));
    assert!(f["message"].as_str().unwrap().contains("passes threads=, which event_filter no longer has"), "{}", f["message"]);
}

const TS_FILTER: &str = "export function eventFilter(channel: string, // see: the docs\n  threads?: string[]): string {\n  return channel;\n}\n";
const TS_CALLER: (&str, &str) = ("src/use.ts", "import { eventFilter } from './events.js';\n\nexport const mine = (): string => eventFilter('c');\n");

#[test]
fn typescript_a_parameter_added_to_a_multi_line_signature_with_a_line_comment_lands() {
    let res = signature_race(&[("src/events.ts", TS_FILTER)], TS_CALLER, ("src/events.ts", "threads?: string[]): string {", "threads?: string[], since?: number): string {"));
    assert_eq!(json!([res.code, res.result, res.blocking]), json!([land::exit::LANDED, land::LANDED, []]), "{}", show(&res));
}

#[test]
fn typescript_a_required_parameter_added_after_the_comment_is_rejected() {
    let res = signature_race(&[("src/events.ts", TS_FILTER)], TS_CALLER, ("src/events.ts", "threads?: string[]): string {", "threads: string[]): string {"));
    assert_eq!(json!([res.code, res.result]), json!([land::exit::REJECTED, land::REJECTED]), "{}", show(&res));
    let f = res.blocking.iter().find(|x| x["kind"] == finding::WRITE_SKEW && x["path"] == "src/events.ts").unwrap_or_else(|| panic!("{}", show(&res)));
    assert!(f["message"].as_str().unwrap().contains("does not pass threads, which eventFilter now needs"), "{}", f["message"]);
}
