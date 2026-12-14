//! Parity with the recorded outputs of NameRefs: uses, namesIn, namesByLine, resolves, add_write fragments, with and
//! without a reader of the project's files (frozen fixtures, tests/common).

mod common;

use std::collections::HashMap;

use common::{corpus, fixture, u16_at, Check};
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs};
use mascc_stig_lang::*;
use serde_json::{json, Value};

#[test]
fn namerefs_parity() {
    let c = corpus();
    let want = fixture("namerefs");
    let mut projects: HashMap<String, HashMap<String, String>> = HashMap::new();
    for f in &c.files {
        projects.entry(f.project.clone()).or_default().insert(f.path.clone(), f.content.clone());
    }
    let reader = |project: &str| -> mascc_stig_lang::references::Reader {
        let files = projects[project].clone();
        Box::new(move |p: &str| files.get(p).cloned())
    };
    let mut check = Check::new("namerefs");
    let mut refs_cache: HashMap<(usize, bool), NameRefs> = HashMap::new();
    for w in want.as_array().unwrap() {
        let i = w["file"].as_u64().unwrap() as usize;
        let f = &c.files[i];
        let project = &projects[&f.project];
        let content_of = |p: &str| project.get(p).cloned();
        if w.get("fragment").is_some() {
            let frag = w["fragment"].as_str().unwrap();
            let mut ws = NameRefs::new(Some(reader(&f.project)));
            ws.add_write(&f.path, Some(&f.content), Some(frag), Some([5, 12]), None)
                .add_write(&f.path, None, Some(frag), Some([5, 12]), None)
                .add_write(&f.path, Some(&f.content), None, Some([1, 4]), None)
                .add_write(&f.path, None, Some(frag), None, None);
            let mut got = Vec::new();
            let mut defs: Vec<String> = w["fragUses"].as_array().unwrap().iter().map(|x| x[0].as_str().unwrap().to_string()).collect();
            defs.dedup();
            // Recompute over the same definitions the fixture lists (it only lists non-empty results).
            let mut all_defs = defs_of(f, project);
            all_defs.sort_by(|a, b| mascc_stig_lang::js::utf16_cmp(a, b));
            for d in &all_defs {
                let dt = content_of(d).unwrap();
                let names: Vec<String> = extract_symbols(&dt, lang_for(d).unwrap()).into_iter().map(|s| s.qualname).take(40).collect();
                for q in names {
                    let u = ws.uses(d, &q, &[Some(&dt)]);
                    if !u.is_empty() {
                        let list: Vec<Value> = u
                            .iter()
                            .map(|x| {
                                let file_text = if x.path == f.path { &f.content } else { project.get(&x.path).unwrap_or(&f.content) };
                                json!([x.path, x.line, x.name, x.source, x.how, x.index.map(|b| u16_at(file_text, b)), x.free, match x.write { None => json!("unset"), Some(r) => json!(r) }])
                            })
                            .collect();
                        got.push(json!([d, q, list]));
                    }
                }
            }
            check.eq(|| format!("{}: fragment uses", f.path), &json!(got), &w["fragUses"]);
            let spells: Vec<bool> = ["x", "lang", "path", "NameRefs", "h1"].iter().map(|s| ws.spells(s)).collect();
            check.eq(|| format!("{}: spells", f.path), &json!(spells), &w["spells"]);
            continue;
        }
        let with_read = w["read"].as_bool().unwrap();
        let refs = refs_cache.entry((i, with_read)).or_insert_with(|| {
            let mut r = NameRefs::new(if with_read { Some(reader(&f.project)) } else { None });
            r.add(&f.path, &f.content, Lines::All, AddOpts::default());
            r
        });
        let d = w["def"].as_str().unwrap();
        let dt = content_of(d).unwrap();
        let names: Vec<String> = extract_symbols(&dt, lang_for(d).unwrap()).into_iter().map(|s| s.qualname).take(40).collect();
        let label = || format!("{} -> {d} (read: {with_read}, texts: {})", f.path, w["defTexts"]);
        if w["defTexts"] == "def" {
            let texts = [Some(dt.as_str())];
            let mut names_in: Vec<String> = refs.names_in(d, &texts).into_iter().collect();
            names_in.sort_by(|a, b| mascc_stig_lang::js::utf16_cmp(a, b));
            check.eq(|| format!("{}: namesIn", label()), &json!(names_in), &w["namesIn"]);
            let by_line: Vec<Value> = refs
                .names_by_line(d, &texts)
                .into_iter()
                .map(|(l, s)| {
                    let mut v: Vec<String> = s.into_iter().collect();
                    v.sort_by(|a, b| mascc_stig_lang::js::utf16_cmp(a, b));
                    json!([l, v])
                })
                .collect();
            check.eq(|| format!("{}: namesByLine", label()), &json!(by_line), &w["byLine"]);
            let mut uses = Vec::new();
            for q in &names {
                let u = refs.uses(d, q, &texts);
                if !u.is_empty() {
                    let list: Vec<Value> = u.iter().map(|x| json!([x.line, x.name, x.source, x.how, x.index.map(|b| u16_at(&f.content, b)), x.free])).collect();
                    uses.push(json!([q, list]));
                }
            }
            check.eq(|| format!("{}: uses", label()), &json!(uses), &w["uses"]);
        } else {
            let mut names_in: Vec<String> = refs.names_in(d, &[]).into_iter().collect();
            names_in.sort_by(|a, b| mascc_stig_lang::js::utf16_cmp(a, b));
            check.eq(|| format!("{}: namesIn", label()), &json!(names_in), &w["namesIn"]);
            let u0: Vec<Value> = names.iter().take(10).map(|q| json!([q, refs.resolves(d, q, &[])])).collect();
            check.eq(|| format!("{}: resolves", label()), &json!(u0), &w["uses"]);
        }
    }
    check.finish();
}

/// The files a file imports from its project (and itself), as the fixtures' generator found them.
fn defs_of(f: &common::File, project: &HashMap<String, String>) -> Vec<String> {
    let lang = lang_for(&f.path).unwrap();
    let idx = interface_references(&f.content, lang);
    let mut sources: Vec<String> = idx.imports.values().map(|x| x.source.clone()).collect();
    sources.extend(idx.reexports.iter().map(|r| r.source.clone()));
    sources.extend(idx.stars.iter().cloned());
    let mut defs: Vec<String> = Vec::new();
    for s in &sources {
        for c in module_candidates(&f.path, s, lang) {
            if project.contains_key(&c) && !defs.contains(&c) {
                defs.push(c);
            }
        }
    }
    if !defs.contains(&f.path) {
        defs.push(f.path.clone());
    }
    defs
}
