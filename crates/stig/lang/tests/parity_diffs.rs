//! Parity with the recorded outputs on pairs of versions: symbol diffs, signature changes, callee changes, call sites
//! and uses_peer_form across each project (frozen fixtures, tests/common).

mod common;

use std::collections::HashSet;

use common::{corpus, fixture, pairs, Check};
use mascc_stig_lang::callers::{call_sites, callee_changes, uses_peer_form, CalleeChange, WorkLines};
use mascc_stig_lang::livesymbols::symbol_diff;
use mascc_stig_lang::*;
use serde_json::{json, Value};

#[test]
fn diff_parity() {
    // One parse scope: every caller file is parsed and indexed once (outside a scope only the last 32 texts are kept).
    parse_scope(diff_parity_in_scope);
}

fn diff_parity_in_scope() {
    let c = corpus();
    let ps = pairs(&c);
    let want = fixture("diffs");
    let want = want.as_array().unwrap();
    assert_eq!(ps.len(), want.len());
    let mut check = Check::new("diffs");
    let no_judge = |_: &str, _: &str, _: &str, _: &str, _: &str, _: &str, _: usize| None;
    for ((project, path, before, after), w) in ps.iter().zip(want) {
        let lang = lang_for(path).unwrap();
        let d = symbol_diff(before, after, lang);
        check.eq(|| format!("{path}: symbolDiff"), &serde_json::to_value(&d).unwrap(), &w["diff"]);
        check.eq(|| format!("{path}: signatureChanges"), &serde_json::to_value(signature_changes(before, after, lang)).unwrap(), &w["signatureChanges"]);
        let cc: Vec<CalleeChange> = callee_changes(path, d.as_deref().unwrap_or(&[]));
        let cc_json: Vec<Value> = cc
            .iter()
            .map(|x| {
                let mut v = serde_json::to_value(x).unwrap();
                v.as_object_mut().unwrap().remove("change");
                v
            })
            .collect();
        check.eq(|| format!("{path}: calleeChanges"), &json!(cc_json), &w["calleeChanges"]);
        let others: Vec<&common::File> = c.files.iter().filter(|f| f.project == *project && f.path != *path).collect();
        let defs = [Some(before.as_str()), Some(after.as_str())];
        let mut sites = Vec::new();
        let mut peer = Vec::new();
        let all_lines: Vec<HashSet<usize>> = others.iter().map(|f| (1..=f.content.split('\n').count()).collect()).collect();
        for ch in &cc {
            for f in &others {
                let s = call_sites(&f.path, &f.content, ch, &defs, None);
                if !s.is_empty() {
                    sites.push(json!([ch.name, f.path, s]));
                }
            }
            let work: Vec<WorkLines> = others.iter().zip(&all_lines).filter(|(f, _)| lang_for(&f.path).is_some()).map(|(f, l)| WorkLines { path: &f.path, content: &f.content, lines: l }).collect();
            let mut names = vec![ch.name.clone()];
            names.extend(ch.renamed_to.clone());
            for name in names {
                if !cc.iter().any(|x| x.name == name || x.renamed_to.as_deref() == Some(&name)) {
                    continue;
                }
                let a = uses_peer_form(path, Some(before), Some(after), &name, &work, false, &no_judge);
                let b = uses_peer_form(path, Some(before), Some(after), &name, &work, true, &no_judge);
                peer.push(json!([name, a, b]));
            }
        }
        check.eq(|| format!("{path}: callSites"), &json!(sites), &w["sites"]);
        check.eq(|| format!("{path}: usesPeerForm"), &json!(peer), &w["peer"]);
    }
    check.finish();
}
