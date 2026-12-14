//! The text workloads (`--workload text` and `mixed`): the repository passes its own checks; the hidden oracle finds a
//! feature written against a section or setting a disruptor changed; the same feature written against the change
//! passes, and the goal check sees every task's change.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mascc_bench::text::{self, area, script, final_version, Area};
use mascc_bench::workload::{Change, LongParams, LongWorkload, Task, TaskKind, Uses, Variant, WorkloadParams};
use serde_json::Value;

struct Repo {
    dir: PathBuf,
    repo: PathBuf,
}

impl Repo {
    fn new(w: &LongWorkload) -> Repo {
        let dir = tempfile::Builder::new().prefix("mascc-text-").tempdir().unwrap().keep();
        let repo = dir.join("repo");
        for (rel, content) in &w.workload.files {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        for (rel, content) in &w.workload.harness {
            fs::write(dir.join(rel), content).unwrap();
        }
        Repo { dir, repo }
    }

    fn run(&self, script: &str) -> (bool, String) {
        let mut c = Command::new("python3");
        if script == "run_tests.py" || script == "check_docs.py" {
            c.arg(script);
        } else {
            c.arg(self.dir.join(script)).arg(&self.repo);
        }
        let o = c.current_dir(&self.repo).env("PYTHONDONTWRITEBYTECODE", "1").output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    }

    fn goals(&self) -> Value {
        serde_json::from_str(&self.run("goals.py").1).unwrap()
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.repo.join(rel)).unwrap()
    }

    fn write(&self, rel: &str, text: &str) {
        fs::write(self.repo.join(rel), text).unwrap();
    }

    /// Every file of the repository (what a disruptor's search for references reads).
    fn files(&self) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.repo, &self.repo, &mut out);
        out.sort();
        out
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn workload(variant: Variant, seed: f64, revise: Option<f64>) -> LongWorkload {
    let mut p = WorkloadParams::new(seed, 0.0);
    p.tasks = 0;
    variant.generate(&p, &LongParams { revise, ..variant.defaults() }).unwrap()
}

/// The disruptor's change, in every version up to its last, and its references updated everywhere.
fn disrupt(r: &Repo, t: &Task) {
    let change = t.change.unwrap();
    for from in 0..final_version(t.revise) {
        match area(&t.target) {
            Some(a) => {
                let f = text::watched_file(t);
                r.write(&f, &script::change_target(a, change, from, &r.read(&f)));
                for rel in r.files() {
                    let s = r.read(&rel);
                    let u = script::update_refs(a, change, from, &s);
                    if u != s {
                        r.write(&rel, &u);
                    }
                }
            }
            None => {
                let f = format!("pkg/{}.py", t.target);
                r.write(&f, &script::change_helper(&t.target, change, from, &r.read(&f)));
                for rel in r.files().into_iter().filter(|f| f.ends_with(".py")) {
                    let s = r.read(&rel);
                    let u = script::update_calls(&t.target, change, from, &s);
                    if u != s {
                        r.write(&rel, &u);
                    }
                }
            }
        }
    }
}

/// The feature's work as an agent that read its target now would write it.
fn feature(r: &Repo, t: &Task) {
    for &m in t.modules.as_ref().unwrap() {
        match (t.uses, area(&t.target)) {
            (Some(Uses::Docs), Some(a)) => {
                let rel = text::page(a, m);
                let anchor = text::current_anchor(a, &r.read(&format!("docs/{}.md", a.name))).unwrap();
                let key = text::current_key(a, &r.read(&format!("config/{}.json", a.name))).unwrap();
                r.write(&rel, &(r.read(&rel) + &text::feature_section(a, t.id, &anchor, &key)));
            }
            (_, a) => {
                let expr = match a {
                    Some(a) => text::config_get(a, &text::current_key(a, &r.read(&format!("config/{}.json", a.name))).unwrap()),
                    None => text::helper_call(&r.read(&format!("pkg/{}.py", t.target)), &t.target).unwrap(),
                };
                let rel = format!("pkg/m{m}.py");
                r.write(&rel, &(r.read(&rel) + &script::feature_function(t.id, m, a.is_some(), &expr, t.salt % 9 + 1)));
                let trel = format!("tests/test_m{m}.py");
                r.write(&trel, &(r.read(&trel) + &script::feature_test(t.id, m)));
            }
        }
    }
}

#[test]
fn the_text_repositories_pass_their_own_checks_and_the_oracle() {
    for variant in [Variant::Text, Variant::Mixed] {
        for seed in 1..=3 {
            let w = workload(variant, seed as f64, None);
            let r = Repo::new(&w);
            for s in ["run_tests.py", "check_docs.py", "oracle.py", "visible.py"] {
                let (ok, out) = r.run(s);
                assert!(ok, "{variant:?} seed {seed} {s}: {out}");
            }
            let goals = r.goals();
            assert!(w.workload.tasks.iter().all(|t| goals[t.id.to_string()] == Value::Bool(false)), "{goals}");
            assert_eq!(w.pairs.len(), w.long.disruptors);
            if variant == Variant::Mixed {
                let crossing = w.pairs.iter().find(|p| w.workload.tasks[p.feature].uses == Some(Uses::Config)).expect("a crossing pair");
                assert!(matches!(crossing.change, Change::RenameKey | Change::NestKey));
                assert!(w.pairs.iter().any(|p| w.workload.tasks[p.feature].uses.is_none()), "a Python helper pair");
                assert!(w.pairs.iter().any(|p| w.workload.tasks[p.feature].uses == Some(Uses::Docs)), "a docs pair");
            }
        }
    }
}

/// Each pair: the disruptor lands first; the feature written against what it read before is broken (the oracle finds
/// it); written against the change, it passes, and every goal holds.
#[test]
fn a_feature_against_the_old_target_breaks_main_and_against_the_new_one_passes() {
    let mut changes = std::collections::BTreeSet::new();
    for variant in [Variant::Text, Variant::Mixed] {
        for seed in 1..=3 {
            for revise in [None, Some(1.0)] {
                let w = workload(variant, seed as f64, revise);
                for p in &w.pairs {
                    changes.insert(p.change.as_str());
                    let (f, d) = (&w.workload.tasks[p.feature], &w.workload.tasks[p.disruptor]);
                    // Stale: the feature wrote against the original, then the disruptor's change merged in.
                    let stale = Repo::new(&w);
                    feature(&stale, f);
                    let ok_before = stale.run("oracle.py");
                    assert!(ok_before.0, "{}", ok_before.1);
                    let saved: Vec<(String, String)> = f.modules.as_ref().unwrap().iter().map(|m| page_or_module(f, *m)).map(|rel| (rel.clone(), stale.read(&rel))).collect();
                    let fresh = Repo::new(&w);
                    disrupt(&fresh, d);
                    assert!(fresh.run("oracle.py").0, "the disruptor alone keeps main correct: {}", fresh.run("oracle.py").1);
                    assert_eq!(fresh.goals()[d.id.to_string()], Value::Bool(true), "{variant:?} seed {seed} {:?}", p.change);
                    // The merge of the stale feature: its new section or function appended to the disrupted files.
                    for (rel, text) in &saved {
                        let base = Repo::new(&w).read(rel);
                        let added = &text[base.len()..];
                        fresh.write(rel, &(fresh.read(rel) + added));
                    }
                    let (ok, out) = fresh.run("oracle.py");
                    assert!(!ok, "{variant:?} seed {seed}: a feature against the old {:?} must break main", p.change);
                    assert!(out.contains("FAIL"), "{out}");
                    // Adapted: the feature written after the change.
                    let adapted = Repo::new(&w);
                    disrupt(&adapted, d);
                    feature(&adapted, f);
                    let (ok, out) = adapted.run("oracle.py");
                    assert!(ok, "{variant:?} seed {seed} {:?}: {out}", p.change);
                    let g = adapted.goals();
                    assert_eq!([&g[f.id.to_string()], &g[d.id.to_string()]], [&Value::Bool(true), &Value::Bool(true)], "{g}");
                    assert!(adapted.run("run_tests.py").0);
                    let written: String = saved.iter().map(|(rel, _)| adapted.read(rel)).collect();
                    assert!(mascc_bench::live::adapts_to(&p.helper, p.change, p.revised, &written), "{:?} {}", p.change, p.helper);
                }
            }
        }
    }
    assert!(changes.len() >= 6, "the seeds cover the changes: {changes:?}");
}

fn page_or_module(t: &Task, m: usize) -> String {
    match (t.uses, area(&t.target)) {
        (Some(Uses::Docs), Some(a)) => text::page(a, m),
        _ => format!("pkg/m{m}.py"),
    }
}

#[test]
fn the_tasks_are_seeded_and_the_prompts_name_what_changes() {
    let a = workload(Variant::Text, 2.0, Some(0.5));
    let b = workload(Variant::Text, 2.0, Some(0.5));
    assert_eq!(a.workload.files, b.workload.files);
    assert_eq!(a.workload.tasks.iter().map(Task::to_json).collect::<Vec<_>>(), b.workload.tasks.iter().map(Task::to_json).collect::<Vec<_>>());
    for t in &a.workload.tasks {
        let p = mascc_bench::live::prompt(t);
        let ar: &Area = area(&t.target).unwrap();
        match t.kind {
            TaskKind::Feature => assert!(p.contains(&format!("## Feature {}: {}", t.id, ar.title)) && p.contains(&format!("docs/{}.md", ar.name)), "{p}"),
            _ => {
                assert!(p.contains(&text::watched_file(t)), "{p}");
                assert_eq!(p.contains("make a second change"), t.revise);
            }
        }
    }
    // Coverage below 1 keeps a seeded subset of the test files, the same for a seed.
    let mut p = WorkloadParams::new(1.0, 0.0);
    p.coverage = Some(0.5);
    let half = Variant::Text.generate(&p, &Variant::Text.defaults()).unwrap();
    let all = workload(Variant::Text, 1.0, None);
    assert!(half.workload.visible_tests.len() * 2 <= all.workload.visible_tests.len() + 1);
    assert!(half.workload.visible_tests.iter().all(|t| all.workload.visible_tests.contains(t)));
}
