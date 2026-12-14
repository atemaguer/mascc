//! Replays the names rule (mascc-stig-lang `names`) on changes and lines taken from a run's results (the text and mixed sweeps):
//! a helper for tuning that rule, not part of the bench.
//!
//! `names_replay base <text|mixed> <seed> <features> <feature-modules> <disruptors>`: the workload's files as JSON.
//! `names_replay deps < cases.jsonl`: `{id, path, before, after, lines}`: the names the change removes or renames and
//! the lines that refer to one (the landing check's rule for files without a parser).
//! `names_replay judge < cases.jsonl`: for each case `{id, changes: [{path, before, after}], lines: [{path, text}]}`,
//! the change's names and the lines that refer to one: `{id, names: [...], hits: [[line index, name]...]}`.
//! `names_replay rejudge < warnings.jsonl`: for each recorded names warning `{id, path, hunks: [{lines}], why: [{path,
//! how, word}]}` (a notification's detail), whether today's rule still finds one of its reasons: a line reason (`read`,
//! `wrote`) always; a name reason when a name of the shown hunks that today's rule keeps is that word (and, for a
//! definition seen only in its file, the reason is in that file). `{id, kept, reasons: [[word, verdict]...]}`, a verdict
//! `kept`, `dropped` or `unknown` (the word is in no shown line: a hunk was cut).

use std::io::BufRead;

use mascc_bench::workload::{LongParams, Variant};
use mascc_stig_lang::names::{broken_refs, file_kind, hunks, plain, refers, refs_of, removed_names, sees, significant, FileKind, Name, Scope};
use serde_json::{json, Value};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("base") => {
            let variant = if args[1] == "mixed" { Variant::Mixed } else { Variant::Text };
            let n = |i: usize| args[i].parse::<usize>().unwrap();
            let long = LongParams { features: n(3), feature_modules: n(4), disruptors: n(5), revise: Some(0.5) };
            let wl = mascc_bench::live::live_workload(true, variant, &long, args[2].parse().unwrap(), 0.8, 0, 0.0, 1.0).unwrap();
            let files: serde_json::Map<String, Value> = wl.workload.files.iter().map(|(p, t)| (p.clone(), json!(t))).collect();
            println!("{}", Value::Object(files));
        }
        Some("judge") => {
            for line in std::io::stdin().lock().lines() {
                let c: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let none = |_: &str| false;
                let mut names = Vec::new();
                for ch in c["changes"].as_array().unwrap() {
                    let p = ch["path"].as_str().unwrap();
                    for h in hunks(p, ch["before"].as_str().unwrap(), ch["after"].as_str().unwrap()) {
                        names.extend(h.names(&none).into_iter().cloned().collect::<Vec<mascc_stig_lang::names::Name>>());
                    }
                }
                let mut hits = Vec::new();
                let changed: Vec<&str> = c["changes"].as_array().unwrap().iter().map(|ch| ch["path"].as_str().unwrap()).collect();
                for (i, l) in c["lines"].as_array().unwrap().iter().enumerate() {
                    let p = l["path"].as_str().unwrap();
                    let refs = refs_of(p, l["text"].as_str().unwrap());
                    if let Some(n) = names.iter().find(|n| (n.scope != Scope::File || changed.iter().any(|c| sees(c, p))) && refs.iter().any(|r| refers(r, n))) {
                        hits.push(json!([i, n.text]));
                    }
                }
                println!("{}", json!({ "id": c["id"], "names": names.iter().map(|n| n.text.clone()).collect::<Vec<_>>(), "hits": hits }));
            }
        }
        Some("rejudge") => {
            let none = |_: &str| false;
            for line in std::io::stdin().lock().lines() {
                let c: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let path = c["path"].as_str().unwrap();
                // The shown hunks as two texts: context and removed lines before, context and added lines after.
                let (mut before, mut after) = (String::new(), String::new());
                for h in c["hunks"].as_array().into_iter().flatten() {
                    for l in h["lines"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                        match l.split_at(l.len().min(1)) {
                            ("-", t) => before.push_str(&format!("{t}\n")),
                            ("+", t) => after.push_str(&format!("{t}\n")),
                            (_, t) if t.starts_with(" … ") || t.starts_with("… ") => {}
                            (_, t) => {
                                before.push_str(&format!("{t}\n"));
                                after.push_str(&format!("{t}\n"));
                            }
                        }
                    }
                    before.push_str("\n\n\n\n\n\n\n\n");
                    after.push_str("\n\n\n\n\n\n\n\n");
                }
                let hs = hunks(path, &before, &after);
                let names: Vec<Name> = hs.iter().flat_map(|h| h.names(&none).into_iter().cloned()).collect();
                let all: Vec<Name> = hs.iter().flat_map(|h| h.gone.iter().chain(h.came.iter()).chain(h.kept.iter()).cloned()).collect();
                let mut reasons = Vec::new();
                for w in c["why"].as_array().into_iter().flatten() {
                    let how = w["how"].as_str().unwrap_or("");
                    let Some(word) = w["word"].as_str() else {
                        reasons.push(json!([how, "kept"]));
                        continue;
                    };
                    let r = Name { text: word.to_string(), def: false, weak: false, alt: None, key_def: false, local: false, scope: Scope::Any, implements: None };
                    let at = w["path"].as_str().unwrap_or("");
                    let prose = matches!(file_kind(at), FileKind::Markdown | FileKind::Text);
                    let code = file_kind(path) == FileKind::Code;
                    let tests = path.ends_with(".rs") && (path.starts_with("tests/") || path.contains("/tests/"));
                    let verdict = if names.iter().any(|n| (n.scope != Scope::File || sees(path, at)) && !(prose && code && plain(n)) && (n.key() == r.key() || refers(&r, n))) {
                        "kept"
                    } else if all.iter().any(|n| n.key() == r.key()) {
                        "dropped"
                    } else if !significant(&r) || prose && code && plain(&r) || !code && plain(&r) || tests && !sees(path, at) {
                        // Not in the shown lines, but no name of that word could concern this line: too short or a
                        // name of the language; a plain word of code named in prose; a plain word of a text file (a
                        // reference, never a definition); a definition of an integration test, seen by no other file.
                        "dropped (word)"
                    } else {
                        "unknown"
                    };
                    reasons.push(json!([word, verdict]));
                }
                let kept = reasons.iter().any(|r| r[1] == "kept");
                let unknown = !kept && reasons.iter().any(|r| r[1] == "unknown");
                println!("{}", json!({ "id": c["id"], "kept": kept, "unknown": unknown, "reasons": reasons }));
            }
        }
        Some("deps") => {
            // `{id, path, before, after, lines: [{path, text}]}`: what the change removes or renames, and the lines that
            // refer to it (the landing check's text rule).
            for line in std::io::stdin().lock().lines() {
                let c: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let (p, b, a, rr) = (c["path"].as_str().unwrap(), c["before"].as_str().unwrap(), c["after"].as_str().unwrap(), c["renamedRefs"].as_bool().unwrap_or(true));
                let removed = removed_names(p, b, a, rr);
                let ls: Vec<(&str, &str)> = c["lines"].as_array().unwrap().iter().map(|l| (l["path"].as_str().unwrap(), l["text"].as_str().unwrap())).collect();
                let hits: Vec<Value> = broken_refs(p, b, a, ls.iter().copied(), rr).into_iter().map(|(i, n)| json!([i, n.text])).collect();
                println!("{}", json!({ "id": c["id"], "removed": removed.iter().map(|n| n.text.clone()).collect::<Vec<_>>(), "hits": hits }));
            }
        }
        _ => eprintln!("usage: names_replay base <text|mixed> <seed> <features> <feature-modules> <disruptors> | judge"),
    }
}
