//! Selective landing: when a branch's landing is blocked, land
//! the checkpoints no blocking finding implicates, and that don't depend on one that is, and hold back only the rest.

use std::collections::HashMap;

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::Finding;
use mascc_stig_git::git::git_maybe;
use mascc_stig_lang::references::Resolution;

use crate::checkpoints::{Attribution, Checkpoint};
use crate::symbolic::{footprint_of, OwnFootprint, To};

/// The checkpoints that land, and those held back with why.
#[derive(Debug, Clone)]
pub struct Selection {
    pub kept: Vec<Checkpoint>,
    pub held: Vec<(Checkpoint, String)>,
}

const READ_KINDS: &[&str] = &["stale_read", "dirty_read"];
const UNATTRIBUTABLE: &[&str] = &["opaque", "isolation_violation"];

fn last_dot(s: &str) -> &str {
    s.rsplit('.').next().unwrap_or(s)
}

/// Symbol names a finding refers to (labels like `f3_3 (signature)`), last component only.
fn names_of(f: &Finding) -> Vec<String> {
    f.symbols
        .iter()
        .flatten()
        .map(|s| {
            // s.replace(/ \(.*\)$/, ''): from the first " (" whose match runs to a final ")".
            let base = match (s.find(" ("), s.ends_with(')')) {
                (Some(i), true) => &s[..i],
                _ => s.as_str(),
            };
            last_dot(base).to_string()
        })
        .filter(|n| !n.is_empty())
        .collect()
}

/// `closure: false` (landing.scope: maximal) returns only the checkpoints the findings implicate.
pub fn select_checkpoints(cwd: &str, a: &Attribution, blocking: &[Finding], conflicted_files: &[String], closure: bool) -> Option<Selection> {
    let cps = &a.checkpoints;
    let n = cps.len();
    if n < 2 {
        return None;
    }
    if cps.iter().any(|c| git_maybe(cwd, &["rev-list", "--parents", "-n", "1", &c.commit]).unwrap_or_default().split(' ').count() > 2) {
        return None;
    }
    let fp: Vec<OwnFootprint> = cps.iter().map(|c| footprint_of(cwd, &format!("{}^", c.commit), &To::Commit(c.commit.clone()), &c.files)).collect();
    let defines: Vec<IndexSet<String>> =
        fp.iter().map(|f| f.modified.iter().map(|k| last_dot(k.rsplit(':').next().unwrap_or(k)).to_string()).collect()).collect();
    let uses = |i: usize, names: &[String]| names.iter().any(|nm| fp[i].refs.spells(nm) || defines[i].contains(nm));
    let touches = |i: usize, path: Option<&str>| path.is_none_or(|p| cps[i].files.iter().any(|f| f == p));
    let mut why: IndexMap<usize, String> = IndexMap::new();
    let implicate = |why: &mut IndexMap<usize, String>, i: usize, reason: &str| {
        why.entry(i).or_insert_with(|| reason.to_string());
    };
    for f in blocking {
        if UNATTRIBUTABLE.contains(&f.kind.as_str()) {
            return None;
        }
        let at: Vec<usize> = f.call_ids.iter().filter_map(|c| a.of_call(*c)).filter(|x| *x < n).collect::<IndexSet<_>>().into_iter().collect();
        let names = names_of(f);
        let label = format!(
            "{}{}{}",
            f.kind,
            f.path.as_deref().map(|p| format!(" {p}")).unwrap_or_default(),
            if names.is_empty() { String::new() } else { format!(" ({})", names.join(", ")) }
        );
        let hit: Vec<usize> = if READ_KINDS.contains(&f.kind.as_str()) {
            let from = at.iter().copied().min().unwrap_or(0);
            let after: Vec<usize> = cps.iter().map(|c| c.index).filter(|i| *i >= from).collect();
            let h: Vec<usize> = if names.is_empty() { after.clone() } else { after.iter().copied().filter(|i| uses(*i, &names)).collect() };
            if h.is_empty() {
                after
            } else {
                h
            }
        } else {
            let cand: Vec<usize> = if at.is_empty() { cps.iter().map(|c| c.index).filter(|i| touches(*i, f.path.as_deref())).collect() } else { at.clone() };
            let cand: Vec<usize> = cand.into_iter().filter(|i| touches(*i, f.path.as_deref())).collect();
            if cand.is_empty() {
                return None;
            }
            let narrowed: Vec<usize> = if names.is_empty() { cand.clone() } else { cand.iter().copied().filter(|i| uses(*i, &names)).collect() };
            if narrowed.is_empty() {
                cand
            } else {
                narrowed
            }
        };
        for i in hit {
            implicate(&mut why, i, &label);
        }
    }
    for file in conflicted_files {
        let hit: Vec<usize> = cps.iter().filter(|c| c.files.contains(file)).map(|c| c.index).collect();
        if hit.is_empty() {
            return None;
        }
        for i in hit {
            implicate(&mut why, i, &format!("textual conflict in {file}"));
        }
    }
    if why.is_empty() {
        return None;
    }
    let mut grew = closure;
    while grew {
        grew = false;
        // Earlier checkpoints that a held one completes are held with it, and what depends on those in turn.
        let now: HashMap<usize, String> = why.iter().map(|(k, v)| (*k, v.clone())).collect();
        for (k, w) in completed_by_held(cwd, cps, &now) {
            why.insert(k, w);
            grew = true;
        }
        for j in 0..n {
            if why.contains_key(&j) {
                continue;
            }
            let held: Vec<usize> = why.keys().copied().collect();
            for i in held {
                if i >= j {
                    continue;
                }
                let shared = cps[j].files.iter().find(|p| cps[i].files.contains(p)).cloned();
                let used = fp[i]
                    .modified
                    .iter()
                    .map(|k| match k.find(':') {
                        Some(at) => (k[..at].to_string(), k[at + 1..].to_string()),
                        None => (k.clone(), String::new()),
                    })
                    .find(|(file, q)| fp[j].refs.resolves(file, q, &[]) != Resolution::No)
                    .map(|(_, q)| last_dot(&q).to_string());
                if shared.is_some() || used.is_some() {
                    let what = match &shared {
                        Some(s) => format!("both change {s}"),
                        None => format!("uses {}", used.unwrap()),
                    };
                    why.insert(j, format!("depends on held {} ({what})", &cps[i].commit[..cps[i].commit.len().min(7)]));
                    grew = true;
                    break;
                }
            }
        }
    }
    let kept: Vec<Checkpoint> = cps.iter().filter(|c| !why.contains_key(&c.index)).cloned().collect();
    if kept.is_empty() {
        return None;
    }
    Some(Selection { kept, held: cps.iter().filter(|c| why.contains_key(&c.index)).map(|c| (c.clone(), why[&c.index].clone())).collect() })
}

/// One checkpoint's changed lines (`git show -U0`), per file: removed and added, trimmed, blank lines left out.
struct Lines {
    removed: Vec<(String, String)>,
    added: Vec<(String, String)>,
}

fn changed_lines(cwd: &str, commit: &str) -> Lines {
    let mut out = Lines { removed: vec![], added: vec![] };
    let diff = git_maybe(cwd, &["show", "--format=", "-U0", "--no-color", "--no-renames", "--no-ext-diff", commit]).unwrap_or_default();
    let mut file = String::new();
    for l in diff.lines() {
        if let Some(f) = l.strip_prefix("--- ") {
            file = f.strip_prefix("a/").unwrap_or(f).to_string();
        } else if let Some(f) = l.strip_prefix("+++ ") {
            if f != "/dev/null" {
                file = f.strip_prefix("b/").unwrap_or(f).to_string();
            }
        } else if let Some(t) = l.strip_prefix('-') {
            if !t.trim().is_empty() {
                out.removed.push((file.clone(), t.trim().to_string()));
            }
        } else if let Some(t) = l.strip_prefix('+') {
            if !t.trim().is_empty() {
                out.added.push((file.clone(), t.trim().to_string()));
            }
        }
    }
    out
}

/// The identifier-like words of `line`.
fn words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).filter(|w| w.chars().next().is_some_and(|c| !c.is_ascii_digit()))
}

/// The checkpoints a held later checkpoint of the same branch completes or repairs, so that they are held with it
/// (seen in use: a checkpoint removed a function and a later, held one updated its caller; the earlier one landed
/// alone and broke main). `held`: checkpoint index → why. A held checkpoint `i` completes an earlier `k` when
/// - `i` changes a line that uses a definition `k` removed or whose definition line `k` changed (its removed lines
///   spell the name, outside the definition `k` changed), or
/// - `i` removes a line `k` added (it repairs it).
///
/// Returns the new holds (index, why), transitively, oldest first; never one already in `held`.
pub fn completed_by_held(cwd: &str, cps: &[Checkpoint], held: &HashMap<usize, String>) -> Vec<(usize, String)> {
    let Some(&last_held) = held.keys().max() else { return vec![] };
    let lines: Vec<Lines> = cps.iter().take(last_held + 1).map(|c| changed_lines(cwd, &c.commit)).collect();
    // Names whose definition line each checkpoint removed or changed (what a later caller update completes).
    let mut changed_defs: HashMap<usize, IndexSet<String>> = HashMap::new();
    let mut all: HashMap<usize, String> = held.clone();
    let mut out: Vec<(usize, String)> = vec![];
    let mut grew = true;
    while grew {
        grew = false;
        let held_now: Vec<usize> = {
            let mut v: Vec<usize> = all.keys().copied().collect();
            v.sort();
            v
        };
        for k in (0..cps.len().min(last_held + 1)).rev() {
            if all.contains_key(&k) {
                continue;
            }
            for &i in held_now.iter().filter(|&&i| i > k) {
                let defs = changed_defs
                    .entry(k)
                    .or_insert_with(|| {
                        let fp = footprint_of(cwd, &format!("{}^", cps[k].commit), &To::Commit(cps[k].commit.clone()), &cps[k].files);
                        let names: IndexSet<String> = fp.modified.iter().map(|q| last_dot(q.rsplit(':').next().unwrap_or(q)).to_string()).collect();
                        let removed = &lines[k].removed;
                        names.into_iter().filter(|n| removed.iter().any(|(_, l)| words(l).any(|w| w == n))).collect()
                    })
                    .clone();
                let (li, lk) = (&lines[i].removed, &lines[k].added);
                let uses = defs.iter().find(|n| li.iter().any(|(_, l)| words(l).any(|w| w == n.as_str()) && !is_definition_of(l, n)));
                let repairs = lk.iter().find(|a| a.1.len() > 3 && li.contains(a));
                let why = match (uses, repairs) {
                    (Some(n), _) => format!("completed by held {} (it changes the uses of {n})", short(&cps[i].commit)),
                    (None, Some((f, _))) => format!("completed by held {} (it changes lines this one added to {f})", short(&cps[i].commit)),
                    _ => continue,
                };
                all.insert(k, why.clone());
                out.push((k, why));
                grew = true;
                break;
            }
        }
    }
    out.sort_by_key(|(k, _)| *k);
    out
}

fn short(c: &str) -> &str {
    &c[..c.len().min(7)]
}

/// Whether `line` reads as the definition of `name` (`def name`, `function name`, `fn name`, `class name`, …): a
/// later change to the definition itself is not a caller's update.
fn is_definition_of(line: &str, name: &str) -> bool {
    let mut prev: Option<&str> = None;
    for w in words(line) {
        if w == name {
            return prev.is_some_and(|p| ["def", "function", "fn", "class", "struct", "enum", "trait", "interface", "type", "func", "const", "let", "var"].contains(&p));
        }
        prev = Some(w);
    }
    false
}
