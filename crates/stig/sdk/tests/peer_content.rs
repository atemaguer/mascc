//! A peer's content through its workspace's kind: every read of another transaction's
//! files goes through the kind of its workspace. Here a test kind, registered in the registry, serves agent a's files
//! from memory after a's workspace is moved off the disk (as a workspace on another machine, whose files are not here).
//! Agent b must still see a's code: in the live warning's code lines, in an uncommitted read (`read`, what `mascc diff
//! --uncommitted` shows), and in the warning about a peeked symbol that a changes again. Without the kind, the same
//! reads find nothing.
//!
//! The registry is process-wide; each test registers a kind of its own name.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{set_kind, write, Repo};
use mascc_stig_core::workspace::{Content, ContentError, Hunk, SyncOutcome, Target, Workspace, WorkspaceKind};
use mascc_stig_sdk::*;
use serde_json::json;

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const SIGNATURE: &str = "def area(width, height, unit):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const AGAIN: &str = "def area(width, height, unit, scale):\n    return width * height * scale\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const USES_UNIT: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3, \"m\")\n";

/// One peer's files, in memory (shared with the test, which changes them).
type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// A workspace's files from memory: nothing of it on this machine, no git.
struct Memory(Files);

impl Content for Memory {
    fn read(&self, path: &str) -> std::result::Result<Option<Vec<u8>>, ContentError> {
        Ok(self.0.lock().unwrap().get(path).cloned())
    }
    fn describe(&self) -> String {
        "memory".into()
    }
    fn head(&self) -> Option<String> {
        None
    }
    fn base(&self, _: &str, _: Option<&str>) -> Option<String> {
        None
    }
    fn changed_since(&self, _: &str) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
    fn hunks_since(&self, _: &str, _: &str) -> Vec<Hunk> {
        vec![]
    }
    fn status(&self) -> Option<String> {
        None
    }
    fn snapshot(&self) -> Option<String> {
        None
    }
    fn list_files(&self, _: &str) -> Option<Vec<String>> {
        None
    }
    fn grep(&self, _: &str, _: bool, _: &[String]) -> Option<Vec<String>> {
        None
    }
}

/// A kind whose workspaces' content is in memory; records which workspaces it was asked for.
struct MemoryKind {
    name: &'static str,
    files: Files,
    asked: Mutex<Vec<String>>,
}

impl WorkspaceKind for MemoryKind {
    fn name(&self) -> &str {
        self.name
    }
    fn resolve(&self, _: &str) -> Option<Workspace> {
        None
    }
    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
        self.asked.lock().unwrap().push(ws.id.clone());
        Some(Box::new(Memory(self.files.clone())))
    }
    fn sync(&self, _: &Workspace, _: &str, _: &str, _: i64, _: mascc_stig_core::workspace::Hold) -> SyncOutcome {
        SyncOutcome::Skipped { reason: mascc_stig_core::workspace::SkipReason::Failed, files: vec![], detail: "memory".into() }
    }
    fn busy(&self, _: &Workspace) -> Option<String> {
        None
    }
    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target> {
        mascc_stig_git::kinds::local().target(repo, name)
    }
    fn exists(&self, _: &Workspace) -> bool {
        true
    }
}

struct Pair {
    r: Repo,
    _m: Mascc,
    a: Transaction,
    b: Transaction,
    /// Where a's workspace was: it is moved away by `move_a`.
    a_wt: PathBuf,
}

fn pair() -> Pair {
    let r = Repo::new(&[("src/geometry.py", GEOMETRY)], &["a", "b"]);
    let m = open(&r.main, OpenOptions { policy: Some(json!({ "warn": { "uncommitted": true } })), ..Default::default() }).unwrap();
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    let b = m.begin(BeginOptions::new(r.wt("b")).agent("bob")).unwrap();
    let a_wt = r.wt("a").to_path_buf();
    Pair { r, _m: m, a, b, a_wt }
}

impl Pair {
    /// a rewrites geometry.py as `after` (on disk, then observed).
    fn a_writes(&self, before: &str, after: &str) {
        write(&self.a_wt, "src/geometry.py", after);
        self.a.observe(WriteObservation { before: Some(before.into()), after: Some(after.into()), ..WriteObservation::new("src/geometry.py") }).unwrap();
    }

    /// a's workspace leaves the disk (it is renamed out of the way).
    fn move_a(&self) {
        std::fs::rename(&self.a_wt, self.r.base.join("elsewhere")).unwrap();
        assert!(!self.a_wt.exists());
    }

    /// Make a's workspace one of a memory kind (named `name`) with a's files as they were on disk.
    fn install(&self, name: &'static str, files: &[(&str, &str)]) -> Arc<MemoryKind> {
        let map: HashMap<String, Vec<u8>> = files.iter().map(|(p, t)| (p.to_string(), t.as_bytes().to_vec())).collect();
        let kind = Arc::new(MemoryKind { name, files: Arc::new(Mutex::new(map)), asked: Mutex::new(vec![]) });
        mascc_stig_core::workspace::register(kind.clone());
        set_kind(&self.r, self.a.workspace_id(), name);
        kind
    }
}

/// b reads geometry.py after a changed area's signature and a's workspace moved off the disk: b's warnings, a's
/// workspace id, and the workspaces the memory kind was asked for (with it: `kind` names it).
fn read_after_write(kind: Option<&'static str>) -> (Vec<Warning>, String, Vec<String>) {
    let p = pair();
    p.a_writes(GEOMETRY, SIGNATURE);
    p.b.invalidations().unwrap();
    p.move_a();
    let installed = kind.map(|k| p.install(k, &[("src/geometry.py", SIGNATURE)]));
    p.b.observe(ReadObservation::new("src/geometry.py")).unwrap();
    // b only read it: the stale read comes with the digest.
    let ws = p.b.invalidations_with(&InvalidationsOptions { digest: true, ..Default::default() }).unwrap();
    let asked = installed.as_ref().map(|i| i.asked.lock().unwrap().clone()).unwrap_or_default();
    (ws.warnings, p.a.workspace_id().to_string(), asked)
}

#[test]
fn the_live_warning_shows_the_peer_s_code_from_its_kind() {
    let (ws, a, asked) = read_after_write(Some("test-memory-live"));
    let w = ws.iter().find(|w| w.path.as_deref() == Some("src/geometry.py")).unwrap_or_else(|| panic!("a warning about geometry.py: {ws:?}"));
    assert!(w.text.contains("  Diff:\n    -def area(width, height):\n    +def area(width, height, unit):\n"), "the code lines are a's, from its kind: {}", w.text);
    assert_eq!(w.symbol.as_deref(), Some("area"), "{w:?}");
    assert!(!asked.is_empty() && asked.iter().all(|w| *w == a), "asked for a's workspace only: {asked:?}");
}

#[test]
fn without_the_kind_a_moved_workspace_shows_no_code() {
    let (ws, _, _) = read_after_write(None);
    assert!(!ws.iter().any(|w| w.text.contains("def area(width, height, unit)")), "{ws:?}");
}

#[test]
fn the_uncommitted_read_and_the_peek_dependency_use_the_kind() {
    let p = pair();
    p.a_writes(GEOMETRY, SIGNATURE);
    p.move_a();
    let ru = ReadOptions::uncommitted();
    // Without the source, a's work is gone: nothing to show.
    assert!(p.b.read("area", &ru).unwrap().peers.is_empty());

    let installed = p.install("test-memory-read", &[("src/geometry.py", SIGNATURE)]);
    let s = p.b.read("area", &ru).unwrap();
    assert_eq!(s.peers.len(), 1, "{s:?}");
    let v = &s.peers[0];
    assert_eq!(v.work.who, "alice (workspace wt-a, branch a)");
    assert_eq!(v.text.as_deref(), Some("def area(width, height, unit):\n    return width * height"));
    assert_eq!(v.state.as_deref(), Some("uncommitted"), "no git in a workspace that isn't here");
    assert_eq!(v.version.as_deref(), Some(common::blob_oid(SIGNATURE).as_str()));
    let f = p.b.read("src/geometry.py", &ru).unwrap();
    assert_eq!(f.peers[0].text.as_deref(), Some(SIGNATURE), "the whole file, by path");

    // b builds on what it read; a changes area again (only its served files change): b is told, with the new code.
    let report = p.r.wt("b").join("src/report.py");
    write(p.r.wt("b"), "src/report.py", USES_UNIT);
    p.b.observe(WriteObservation {
        created: true,
        after: Some(USES_UNIT.into()),
        tool: Some(("Write".into(), json!({ "file_path": report.to_str().unwrap(), "content": USES_UNIT }))),
        ..WriteObservation::new("src/report.py")
    })
    .unwrap();
    p.b.invalidations().unwrap();
    installed.files.lock().unwrap().insert("src/geometry.py".into(), AGAIN.as_bytes().to_vec());
    let ws = p.b.invalidations().unwrap();
    let w = ws.iter().find(|w| w.text.contains("changed area again")).unwrap_or_else(|| panic!("told about the change: {ws:?}"));
    assert!(w.text.contains("scale"), "the new code, from its kind: {}", w.text);
    assert!(!ws.iter().any(|w| w.text.contains("dropped its change")), "a's work is not taken for dropped: {ws:?}");
}
