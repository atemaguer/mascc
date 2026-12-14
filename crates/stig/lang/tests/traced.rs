//! Traced access: what a trace of an opaque shell command adds to the call's accesses (`extract::merge_traced`), from
//! a recorded strace trace (tests/fixtures/trace/opaque.strace). No Linux and no strace needed: the trace was recorded
//! once in a container: `scripts/trace/container-test.sh --record crates/stig/lang/tests/fixtures/trace/opaque.strace`
//! records it again (scripts/trace/record.sh).
//!
//! The recorded command, in a clean workspace /w (replaced by a temporary directory here):
//! ```sh
//! python3 -m unittest -q                      # imports tests/test_util.py, app/util.py, app/config.py; writes __pycache__
//! python3 - <<PY                              # reads notes.txt from byte 9; writes report.txt and /tmp/scratch
//! f = open("notes.txt"); f.seek(9); f.read(9)
//! open("report.txt", "w").write("ok\n")
//! open("/tmp/scratch", "w").write("x")
//! PY
//! git status --short                          # reads .git
//! sed -i "s/RATE = 3/RATE = 4/" app/config.py # reads app/config.py, writes a temporary file and renames it onto it
//! ```

use std::collections::HashMap;
use std::fs;

use mascc_stig_core::policy::default_policy;
use mascc_stig_core::trace::{parse_strace, TraceOp, TracedAccess};
use mascc_stig_core::types::{AccessMode, AccessRecord};
use mascc_stig_lang::extract::{blob_oid, byte_lines, merge_traced, ExtractCtx, TraceSources};
use serde_json::json;

const CONFIG: &str = "RATE = 3\n\n\ndef scale(x):\n    return x * RATE\n";
const UTIL: &str = "from app.config import scale\n\n\ndef area(w, h):\n    return scale(w) * h\n";
const TEST: &str = "import unittest\nfrom app.util import area\n\n\nclass T(unittest.TestCase):\n    def test_area(self):\n        self.assertEqual(area(1, 2), 6)\n";
const NOTES: &str = "line one\nline two\nline three\nline four\n";

/// A workspace as the recorded command left it, its HEAD (the files before), and the trace with /w replaced by it.
struct Scene {
    _dir: tempfile::TempDir,
    root: String,
    head: HashMap<String, String>,
    traced: Vec<TracedAccess>,
}

fn scene() -> Scene {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap().to_string_lossy().into_owned();
    let head: HashMap<String, String> = [("app/config.py", CONFIG), ("app/util.py", UTIL), ("app/__init__.py", ""), ("tests/__init__.py", ""), ("tests/test_util.py", TEST), ("notes.txt", NOTES)]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (rel, text) in &head {
        let p = dir.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, if rel == "app/config.py" { text.replace("RATE = 3", "RATE = 4") } else { text.clone() }).unwrap();
    }
    fs::write(dir.path().join("report.txt"), "ok\n").unwrap();
    let raw = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/trace/opaque.strace")).unwrap();
    let text = raw.replace("</w>", &format!("<{root}>")).replace("</w/", &format!("<{root}/")).replace("\"/w/", &format!("\"{root}/")).replace("\"/w\"", &format!("\"{root}\""));
    let traced = parse_strace(&text, &root);
    Scene { _dir: dir, root, head, traced }
}

fn exec_record() -> AccessRecord {
    let mut e = AccessRecord::new(AccessMode::Exec);
    e.detail = Some(serde_json::from_value(json!({"command": "…", "opaque": true})).unwrap());
    e
}

fn merged(s: &Scene, mut out: Vec<AccessRecord>, dirty_before: Option<&[String]>) -> Vec<AccessRecord> {
    let ctx = ExtractCtx { cwd: s.root.clone(), workspaces: vec![s.root.clone()], ids: HashMap::new() };
    let policy = default_policy();
    let ignored = |_root: &str, rel: &str| policy.workspaces.trace_ignored(rel);
    let head_text = |_root: &str, rel: &str| s.head.get(rel).map(|t| t.as_bytes().to_vec());
    let sources = TraceSources { ignored: &ignored, head_text: &head_text, dirty_before };
    merge_traced(&mut out, &s.traced, None, &ctx, &sources);
    out
}

fn of<'a>(v: &'a [AccessRecord], mode: AccessMode, path: &str) -> Vec<&'a AccessRecord> {
    v.iter().filter(|a| a.mode == mode && a.resource.as_ref().is_some_and(|r| r.path == path)).collect()
}

fn lines(a: &AccessRecord) -> (Option<i64>, Option<i64>) {
    (a.line_start, a.line_end)
}

#[test]
fn the_trace_sees_every_process_of_the_call() {
    let s = scene();
    let has = |p: &str, op: TraceOp| s.traced.iter().any(|a| a.path == format!("{}/{p}", s.root) && a.op == op);
    assert!(has("app/config.py", TraceOp::Read) && has("tests/test_util.py", TraceOp::Read) && has("notes.txt", TraceOp::Read));
    assert!(has("report.txt", TraceOp::Write) && has("app/config.py", TraceOp::Write));
    assert!(s.traced.iter().any(|a| a.path == "/tmp/scratch" && a.op == TraceOp::Write));
    assert!(s.traced.iter().any(|a| a.path.contains("/.git/") && a.op == TraceOp::Read), "git status read the repository");
    let programs: std::collections::BTreeSet<_> = s.traced.iter().filter_map(|a| a.program.clone()).collect();
    assert!(programs.contains("python3") && programs.contains("git") && programs.contains("sed"), "{programs:?}");
}

#[test]
fn reads_and_writes_of_workspace_files_only() {
    let s = scene();
    let out = merged(&s, vec![exec_record()], Some(&[]));
    let reads: Vec<String> = out.iter().filter(|a| a.mode == AccessMode::Read).map(|a| a.resource.as_ref().unwrap().path.clone()).collect();
    let mut sorted = reads.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, vec!["app/__init__.py", "app/config.py", "app/util.py", "notes.txt", "tests/__init__.py", "tests/test_util.py"], "no toolchain, no /tmp, no .git, no __pycache__");
    let writes: Vec<String> = out.iter().filter(|a| a.mode == AccessMode::Write).map(|a| a.resource.as_ref().unwrap().path.clone()).collect();
    assert_eq!(writes, vec!["report.txt", "app/config.py"], "the sed temporary file was made and renamed away: not a write");
    assert!(out.iter().all(|a| a.resource.as_ref().is_none_or(|r| r.scope == "repo")));
}

#[test]
fn a_read_is_of_the_version_the_call_saw_with_the_lines_it_read() {
    let s = scene();
    let out = merged(&s, vec![exec_record()], Some(&[]));
    // Read whole by the import and by sed, then rewritten by sed: the version before the call (HEAD's).
    let config = of(&out, AccessMode::Read, "app/config.py");
    assert_eq!(config.len(), 1);
    assert_eq!((lines(config[0]), config[0].version_before.clone()), ((Some(1), Some(5)), Some(blob_oid(CONFIG.as_bytes()))));
    // The script seeks to byte 9; Python's buffer then reads the rest of the file (bytes 9..39): lines 2 to 4, what
    // the process read, not only what the script used. (git status read all of it too: git's reads are left out.)
    let notes = of(&out, AccessMode::Read, "notes.txt");
    assert_eq!((notes.len(), lines(notes[0]), notes[0].version_before.clone()), (1, (Some(2), Some(4)), Some(blob_oid(NOTES.as_bytes()))));
    let d = notes[0].detail.as_ref().unwrap();
    assert_eq!((d["via"].as_str(), d["program"].as_str()), (Some("trace"), Some("python3")));
    assert_eq!(lines(of(&out, AccessMode::Read, "tests/test_util.py")[0]), (Some(1), Some(7)));
    assert_eq!(lines(of(&out, AccessMode::Read, "app/__init__.py")[0]), (None, None), "an empty file has no lines");
}

#[test]
fn a_write_has_its_changed_lines_when_the_file_was_heads_before() {
    let s = scene();
    let out = merged(&s, vec![exec_record()], Some(&[]));
    let w = of(&out, AccessMode::Write, "app/config.py");
    assert_eq!(w.len(), 1);
    assert_eq!((lines(w[0]), w[0].old_start, w[0].old_end), ((Some(1), Some(1)), Some(1), Some(1)));
    assert_eq!(w[0].version_before, Some(blob_oid(CONFIG.as_bytes())));
    let r = of(&out, AccessMode::Write, "report.txt");
    assert_eq!(r[0].detail.as_ref().unwrap()["created"], json!(true));
    // Without knowing the files before (no `git status` at Pre): writes of unknown ranges, reads of the file now.
    let out = merged(&s, vec![exec_record()], None);
    let w = of(&out, AccessMode::Write, "app/config.py");
    assert_eq!((w[0].detail.as_ref().unwrap()["ranges"].as_str(), w[0].version_before.clone()), (Some("unknown"), None));
    assert_eq!(of(&out, AccessMode::Read, "app/config.py")[0].version_before, None, "read and rewritten, the version read is unknown");
}

#[test]
fn what_the_hook_recorded_wins_and_the_call_is_no_longer_opaque() {
    let s = scene();
    let mut parsed = AccessRecord::new(AccessMode::Read);
    parsed.resource = Some(mascc_stig_core::types::ResourceKey { kind: "file".into(), scope: "repo".into(), path: "notes.txt".into(), symbol: String::new(), facet: String::new(), predicate: String::new() });
    parsed.line_start = Some(4);
    parsed.line_end = Some(4);
    let out = merged(&s, vec![exec_record(), parsed], Some(&[]));
    let notes = of(&out, AccessMode::Read, "notes.txt");
    assert_eq!((notes.len(), lines(notes[0])), (1, (Some(4), Some(4))), "not counted twice");
    let d = out[0].detail.as_ref().unwrap();
    assert_eq!((d["opaque"].clone(), d["traced"].clone()), (json!(false), json!(true)));
}

#[test]
fn the_policy_list_and_git_ignored_files_are_left_out() {
    let s = scene();
    let ctx = ExtractCtx { cwd: s.root.clone(), workspaces: vec![s.root.clone()], ids: HashMap::new() };
    let ignored = |_root: &str, rel: &str| rel.starts_with("tests/") || rel == "report.txt";
    let head_text = |_root: &str, rel: &str| s.head.get(rel).map(|t| t.as_bytes().to_vec());
    let mut out = vec![exec_record()];
    merge_traced(&mut out, &s.traced, None, &ctx, &TraceSources { ignored: &ignored, head_text: &head_text, dirty_before: Some(&[]) });
    assert!(out.iter().all(|a| a.resource.as_ref().is_none_or(|r| !r.path.starts_with("tests/") && r.path != "report.txt")));
    // The default list.
    let p = default_policy().workspaces;
    for (path, out) in [("app/__pycache__/util.cpython-311.pyc", true), ("x.pyc", true), ("web/node_modules/a/b.js", true), (".venv/lib/x.py", true), ("target/release/x", true), ("src/target/x.rs", false), ("app/util.py", false)] {
        assert_eq!(p.trace_ignored(path), out, "{path}");
    }
}

#[test]
fn byte_ranges_to_lines() {
    let t = "ab\ncd\nef\n";
    assert_eq!(byte_lines(t, &[(0, 9)]), vec![[1, 3]]);
    assert_eq!(byte_lines(t, &[(3, 4), (7, 8)]), vec![[2, 3]], "adjacent lines merge");
    assert_eq!(byte_lines(t, &[(0, 1), (6, 7)]), vec![[1, 1], [3, 3]]);
    assert_eq!(byte_lines(t, &[(2, 3)]), vec![[1, 1]], "a newline belongs to its line");
    assert_eq!(byte_lines(t, &[(9, 20)]), Vec::<[i64; 2]>::new(), "past the end");
}
