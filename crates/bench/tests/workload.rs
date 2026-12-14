//! The workload, the oracle and the projections.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use mascc_bench::run::{aggregate, projected, task_work, to_csv, to_fixed};
use mascc_bench::sim::{resolve_add_add, Recovery, RecoveryRec, RunResult};
use mascc_bench::workload::{generate, Workload, WorkloadParams, RUNNER};
use regex::Regex;

fn params(seed: f64, skew: f64, tasks: usize) -> WorkloadParams {
    WorkloadParams { tasks, ..WorkloadParams::new(seed, skew) }
}

fn file<'a>(w: &'a Workload, rel: &str) -> &'a str {
    &w.files.iter().find(|(k, _)| k == rel).unwrap_or_else(|| panic!("{rel}")).1
}

fn tasks_json(w: &Workload) -> Vec<serde_json::Value> {
    w.tasks.iter().map(|t| t.to_json()).collect()
}

#[test]
fn workload_generation_is_deterministic_per_seed() {
    let a = generate(&params(3.0, 1.5, 8)).unwrap();
    assert_eq!(a.files, generate(&params(3.0, 1.5, 8)).unwrap().files);
    assert_eq!(tasks_json(&a), tasks_json(&generate(&params(3.0, 1.5, 8)).unwrap()));
    assert_ne!(tasks_json(&a), tasks_json(&generate(&params(4.0, 1.5, 8)).unwrap()));
    let wl = generate(&params(1.0, 0.8, 8)).unwrap();
    for f in ["run_tests.py", "pkg/m0.py", "tests/test_m3.py"] {
        file(&wl, f);
    }
    for t in &wl.tasks {
        if let Some(cm) = t.caller_module {
            assert!((cm as i64) < t.target_module, "callers live in lower modules (call DAG)");
        }
    }
}

#[test]
fn skew_concentrates_tasks_on_hot_functions() {
    let distinct = |skew: f64| {
        let mut s = std::collections::HashSet::new();
        for seed in 1..=10 {
            for t in generate(&params(seed as f64, skew, 20)).unwrap().tasks {
                s.insert(t.target);
            }
        }
        s.len()
    };
    assert!(distinct(2.0) < distinct(0.0));
}

struct Materialized {
    dir: PathBuf,
    repo: PathBuf,
}

impl Materialized {
    fn new(wl: &Workload) -> Materialized {
        let dir = tempfile::Builder::new().prefix("mascc-wl-").tempdir().unwrap().keep();
        let repo = dir.join("repo");
        for (rel, content) in &wl.files {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        for (rel, content) in &wl.harness {
            fs::write(dir.join(rel), content).unwrap();
        }
        Materialized { dir, repo }
    }

    fn py(&self, script: &str) -> (Option<i32>, String, u128) {
        let t0 = Instant::now();
        let mut c = Command::new("python3");
        if script == "run_tests.py" {
            c.arg(script);
        } else {
            c.arg(self.dir.join(script)).arg(&self.repo);
        }
        let o = c.current_dir(&self.repo).env("PYTHONDONTWRITEBYTECODE", "1").output().unwrap();
        (o.status.code(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)), t0.elapsed().as_millis())
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.repo.join(rel)
    }
}

impl Drop for Materialized {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn the_generated_repo_passes_its_own_tests() {
    let m = Materialized::new(&generate(&params(1.0, 1.0, 8)).unwrap());
    let (code, out, _) = m.py("run_tests.py");
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn workload_settings_the_defaults_generate_the_workload_of_before_the_settings() {
    for (seed, skew) in [(1.0, 0.8), (4.0, 1.5), (7.0, 0.0)] {
        let before = generate(&params(seed, skew, 12)).unwrap();
        let explicit = generate(&WorkloadParams { test_seconds: Some(0.0), coverage: Some(1.0), ..params(seed, skew, 12) }).unwrap();
        assert_eq!(explicit.files, before.files);
        assert_eq!(tasks_json(&explicit), tasks_json(&before));
        assert_eq!(file(&before, "run_tests.py"), RUNNER, "no sleep in the runner");
        assert_eq!(before.visible_tests.len(), 16);
        assert!(before.tasks.iter().all(|t| !t.untested));
        for m in 0..4 {
            for k in 0..4 {
                assert!(file(&before, &format!("tests/test_m{m}.py")).contains(&format!("def test_f{m}_{k}()")));
            }
        }
        assert!(!before.files.iter().any(|(f, _)| f.contains("oracle") || f.contains("visible")));
    }
}

fn replace_calls_f2_3(src: &str) -> String {
    let src = src.replacen("def f2_3(x)", "def f2_3(x, p1)", 1);
    let r = Regex::new(r"\bf2_3\(([^()]*)\)").unwrap();
    let mut out = String::new();
    let mut last = 0;
    for c in r.captures_iter(&src) {
        let m = c.get(0).unwrap();
        if src[..m.start()].ends_with("def ") {
            continue;
        }
        out.push_str(&src[last..m.start()]);
        out.push_str(&format!("f2_3({}, 1)", &c[1]));
        last = m.end();
    }
    out.push_str(&src[last..]);
    out
}

#[test]
fn the_oracle_calls_every_function_at_its_declared_arity_and_decides_on_pkg_alone() {
    let m = Materialized::new(&generate(&params(1.0, 0.8, 8)).unwrap());
    assert_eq!(m.py("oracle.py").0, Some(0));
    assert!(m.py("oracle.py").1.contains("16 passed, 0 failed"));
    for rel in ["pkg/m0.py", "pkg/m1.py", "pkg/m2.py", "tests/test_m2.py"] {
        let src = fs::read_to_string(m.path(rel)).unwrap();
        fs::write(m.path(rel), replace_calls_f2_3(&src)).unwrap();
    }
    let append = |p: &Path, s: &str| {
        let t = fs::read_to_string(p).unwrap();
        fs::write(p, t + s).unwrap();
    };
    append(&m.path("pkg/m0.py"), "\n\ndef g4_1(x):\n    return m2.f2_3(x) + 1\n");
    append(&m.path("tests/test_m0.py"), "\n\ndef test_g4_1():\n    assert isinstance(m0.g4_1(1), int)\n");
    let (visible, oracle) = (m.py("run_tests.py"), m.py("oracle.py"));
    assert_eq!(visible.0, Some(1));
    assert_eq!(oracle.0, Some(1));
    assert_eq!(oracle.1, visible.1, "with the full suite, the oracle reports what the visible suite reports");
    assert!(Regex::new(r"FAIL test_m0\.py::test_g4_1: TypeError").unwrap().is_match(&oracle.1));
    fs::remove_dir_all(m.path("tests")).unwrap();
    assert!(m.py("oracle.py").1.contains("FAIL test_m0.py::test_g4_1: TypeError"));
    let m3 = m.path("pkg/m3.py");
    fs::write(&m3, fs::read_to_string(&m3).unwrap().replacen("def f3_0(", "def renamed(", 1)).unwrap();
    assert!(m.py("oracle.py").1.contains("FAIL test_m3.py::test_f3_0: AttributeError"));
}

#[test]
fn coverage_a_seeded_subset_keeps_its_visible_test() {
    let at = |seed: f64, coverage: f64, f: &dyn Fn(WorkloadParams) -> WorkloadParams| {
        generate(&f(WorkloadParams { coverage: Some(coverage), ..params(seed, 0.8, 12) })).unwrap()
    };
    let id = |p: WorkloadParams| p;
    let half = at(1.0, 0.5, &id);
    assert_eq!(half.visible_tests.len(), 8);
    assert_eq!(at(1.0, 0.5, &|p| WorkloadParams { skew: 1.5, test_seconds: Some(120.0), ..p }).visible_tests, half.visible_tests);
    assert_ne!(at(2.0, 0.5, &id).visible_tests, half.visible_tests);
    for m in 0..4 {
        for k in 0..4 {
            let f = format!("f{m}_{k}");
            assert_eq!(file(&half, &format!("tests/test_m{m}.py")).contains(&format!("def test_{f}()")), half.visible_tests.contains(&f), "{f}");
        }
    }
    let full = at(1.0, 1.0, &id);
    for (rel, src) in &full.files {
        if !rel.starts_with("tests/") {
            assert_eq!(file(&half, rel), src);
        }
    }
    let strip = |w: &Workload| {
        w.tasks
            .iter()
            .map(|t| {
                let mut v = t.to_json();
                v.as_object_mut().unwrap().remove("untested");
                v
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&half), strip(&full));
    let callers = |c: f64| (1..=10).flat_map(|s| at(s as f64, c, &id).tasks.into_iter().filter(|t| t.kind.as_str() == "caller")).collect::<Vec<_>>();
    assert!(callers(0.5).iter().any(|t| t.untested) && callers(0.5).iter().any(|t| !t.untested));
    assert!(callers(0.0).iter().all(|t| t.untested));
    assert!(half.tasks.iter().all(|t| !t.untested || t.kind.as_str() == "caller"));
    let none = Materialized::new(&at(1.0, 0.0, &id));
    assert_eq!(none.py("run_tests.py").0, Some(0));
    assert!(none.py("run_tests.py").1.contains("0 passed, 0 failed"));
    assert!(none.py("oracle.py").1.contains("16 passed, 0 failed"));
}

#[test]
fn test_duration_run_tests_takes_test_seconds_and_the_harness_does_not() {
    let m = Materialized::new(&generate(&WorkloadParams { test_seconds: Some(1.5), ..params(1.0, 0.8, 8) }).unwrap());
    let slow = m.py("run_tests.py");
    assert_eq!(slow.0, Some(0), "{}", slow.1);
    assert!(slow.2 >= 1500);
    for script in ["oracle.py", "visible.py"] {
        let r = m.py(script);
        assert_eq!(r.0, Some(0), "{}", r.1);
    }
    assert!(m.py("visible.py").1.contains("16 passed, 0 failed"));
}

#[test]
fn add_add_conflicts_resolve_by_keeping_both_sides_and_modify_conflicts_do_not() {
    let add_add = ["def a():", "    return 1", "<<<<<<< HEAD", "", "def g1(x):", "    return 1", "||||||| base", "=======", "", "def g2(x):", "    return 2", ">>>>>>> t3", ""].join("\n");
    assert_eq!(resolve_add_add(&add_add).unwrap(), ["def a():", "    return 1", "", "def g1(x):", "    return 1", "", "def g2(x):", "    return 2", ""].join("\n"));
    let modify = ["<<<<<<< HEAD", "    return x + 2", "||||||| base", "    return x + 1", "=======", "    return x + 3", ">>>>>>> t3", ""].join("\n");
    assert_eq!(resolve_add_add(&modify), None);
    assert_eq!(resolve_add_add("no conflicts\n").unwrap(), "no conflicts\n");
}

#[test]
fn recovery_cost_a_redo_is_a_full_task_and_a_rebase_or_repair_a_fraction() {
    let rec = |task, strategy, degraded| RecoveryRec { task, strategy, degraded, share: None };
    let r = RunResult {
        condition: "check".into(),
        recovery: Recovery::Repair,
        tasks: 4,
        agents: 2,
        correct: 4,
        recoveries: vec![rec(0, Recovery::Repair, false), rec(1, Recovery::Repair, true), rec(1, Recovery::Redo, false)],
        ..RunResult::default()
    };
    assert_eq!(task_work(&r, 0.2).iter().map(|w| to_fixed(*w, 2)).collect::<Vec<_>>(), ["1.20", "3.20", "1.00", "1.00"]);
    let (steady, batch) = projected(&r, 300.0, 0.2);
    assert_eq!(to_fixed(steady, 3), to_fixed(4.0 / (((6.4 / 2.0) * 300.0) / 3600.0), 3));
    assert_eq!(to_fixed(batch, 3), to_fixed(4.0 / ((3.2 * 300.0) / 3600.0), 3));
    let clean = RunResult { recoveries: vec![], ..r };
    let p = projected(&clean, 300.0, 0.2);
    assert_eq!(p.0, p.1);
    let rows = aggregate(&[clean], 300.0, 0.2);
    assert!(to_csv(&rows).starts_with("condition,recovery,skew,runs,"));
}
