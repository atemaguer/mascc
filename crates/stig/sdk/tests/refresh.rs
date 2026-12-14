//! automation.sync through the SDK: txn.sync() and observe(). What the hook does
//! is in the conformance suite (crates/conformance/tests/sync.rs). Here bob is a second SDK transaction that
//! commits.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use common::{git, write, Repo};
use mascc_stig_sdk::*;
use serde_json::json;

const H0: &str = "# helper h0\n\n\ndef h0(x):\n    return x + 7\n";
const H0_SCALE: &str = "# helper h0\n\n\ndef h0(x, scale):\n    return (x + 7) * scale\n";
const M10: &str = "# module m10\nfrom pkg import h0\n\n\ndef f10_0(x):\n    return h0.h0(x) + 3\n\n\ndef f10_1(x):\n    return x + 4\n";
const OTHER: &str = "# other\n\n\ndef other(x):\n    return x - 1\n";

fn repo(workspaces: &[&str]) -> Repo {
    let m11 = M10.replace("10", "11");
    Repo::new(&[("pkg/__init__.py", ""), ("pkg/h0.py", H0), ("pkg/m10.py", M10), ("pkg/m11.py", &m11), ("pkg/other.py", OTHER), ("README.md", "# demo\n")], workspaces)
}

fn policy(r: &Repo, sync: &str) {
    r.local_policy(
        &json!({
            "version": 1, "warn": { "enabled": true, "max_per_delivery": 10, "uncommitted": true }, "default_action": "warn",
            "landing": { "reads": "read-committed", "scope": "whole" },
            "automation": { "boundaries": "manual", "landing": "manual", "sync": sync },
        })
        .to_string(),
    );
}

fn feat() -> String {
    format!("{M10}\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n")
}

/// bob (wt-b) changes h0's signature and updates the existing calls, commits, and lands it through the landing check.
fn bob_lands_scale(r: &Repo, m: &Mascc) {
    let bob = m.begin(BeginOptions::new(r.wt("b")).agent("bob")).unwrap();
    let wt = r.wt("b");
    bob.observe(ReadObservation::new("pkg/h0.py")).unwrap();
    for (file, before, after) in [
        ("pkg/h0.py", H0.to_string(), H0_SCALE.to_string()),
        ("pkg/m10.py", M10.to_string(), M10.replace("h0.h0(x) + 3", "h0.h0(x, 1) + 3")),
        ("pkg/m11.py", M10.replace("10", "11"), M10.replace("10", "11").replace("h0.h0(x) + 3", "h0.h0(x, 1) + 3")),
    ] {
        write(wt, file, &after);
        bob.observe(WriteObservation { before: Some(before), after: Some(after), ..WriteObservation::new(file) }).unwrap();
    }
    git(wt, &["commit", "-q", "-am", "h0: scale"]);
    let landed = bob.commit(&LandOptions::default()).unwrap();
    assert_eq!(landed.result, LandOutcome::Landed, "{landed:?}");
}

fn snapshot(wt: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            if e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(wt, wt, &mut out);
    out
}

fn skipped(r: &SyncResult) -> Option<SyncSkipReason> {
    match r {
        SyncResult::Skipped { reason, .. } => Some(*reason),
        SyncResult::Merged { .. } => None,
    }
}

#[test]
fn sync_gives_typed_results_merged_no_change_not_clean_policy() {
    let r = repo(&["a", "b", "c"]);
    policy(&r, "advise"); // an explicit sync is allowed under advise
    let m = open(&r.main, OpenOptions::default()).unwrap();
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    a.observe(ReadObservation::new("pkg/h0.py")).unwrap();
    a.observe(WriteObservation { before: Some(M10.into()), after: Some(feat()), ..WriteObservation::new("pkg/m10.py") }).unwrap();
    write(r.wt("a"), "pkg/m10.py", &feat());
    assert_eq!(skipped(&a.sync().unwrap()), Some(SyncSkipReason::NoChange));
    bob_lands_scale(&r, &m);
    let done = a.sync().unwrap();
    match &done {
        SyncResult::Merged { landed, adapt, text, .. } => {
            assert_eq!(landed.iter().map(|l| l.agent.as_str()).collect::<Vec<_>>(), ["bob"]);
            type Sites = Vec<(String, Option<bool>)>;
            let got: Vec<(String, Sites)> = adapt
                .iter()
                .map(|x| (x.symbol.clone(), x.sites.iter().map(|s| (s.at.rsplit_once(':').map_or(s.at.clone(), |(p, _)| p.to_string()), s.old)).collect()))
                .collect();
            assert_eq!(got, vec![("h0".to_string(), vec![("pkg/m10.py".to_string(), Some(true))])]);
            assert!(text.contains("still use the old version"), "{text}");
        }
        other => panic!("merged: {other:?}"),
    }
    let v = serde_json::to_value(&done).unwrap();
    assert_eq!(v["result"], "merged");
    assert!(v.get("fastForward").is_some());
    assert_eq!(a.invalidations().unwrap().iter().filter(|w| w.kind == "refresh").count(), 0, "an explicit sync returns its text; it is not queued");
    assert_eq!(skipped(&a.sync().unwrap()), Some(SyncSkipReason::NoChange));
    let main_work = m.begin(BeginOptions::new(&r.main).agent("dave")).unwrap();
    assert_eq!(skipped(&main_work.sync().unwrap()), Some(SyncSkipReason::Policy));
    // A conflict: the workspace is untouched.
    let c = m.begin(BeginOptions::new(r.wt("c")).agent("carol")).unwrap();
    write(r.wt("c"), "pkg/h0.py", &H0.replace("x + 7", "x + 70"));
    c.observe(WriteObservation { before: Some(H0.into()), ..WriteObservation::new("pkg/h0.py") }).unwrap();
    let before = snapshot(r.wt("c"));
    let nc = c.sync().unwrap();
    assert_eq!(snapshot(r.wt("c")), before);
    match nc {
        SyncResult::Skipped { reason, files, .. } => {
            assert_eq!(reason, SyncSkipReason::NotClean);
            assert_eq!(files, ["pkg/h0.py"]);
        }
        other => panic!("skipped: {other:?}"),
    }
    m.close().unwrap();
}

#[test]
fn observe_syncs_by_itself_under_auto_and_invalidations_have_the_text() {
    let r = repo(&["a", "b"]);
    policy(&r, "auto");
    let m = open(&r.main, OpenOptions::default()).unwrap();
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    a.observe(ReadObservation::new("pkg/h0.py")).unwrap();
    write(r.wt("a"), "pkg/m10.py", &feat());
    a.observe(WriteObservation { before: Some(M10.into()), ..WriteObservation::new("pkg/m10.py") }).unwrap();
    bob_lands_scale(&r, &m);
    a.observe(ReadObservation::new("README.md")).unwrap();
    git(r.wt("a"), &["merge-base", "--is-ancestor", "main", "HEAD"]);
    let ws = a.invalidations().unwrap();
    let synced: Vec<&Warning> = ws.iter().filter(|w| w.kind == "refresh").collect();
    assert_eq!(synced.len(), 1, "{ws:?}");
    assert!(synced[0].text.contains("mascc merged main into this workspace"), "{}", synced[0].text);
    m.close().unwrap();
}
