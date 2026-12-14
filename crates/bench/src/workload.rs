//! The synthetic workload: a seeded Python package plus tasks with controllable contention, and the
//! long workload of the live bench. Same seed, same files and tasks.
//!
//! Repo: pkg/m0.py … pkg/m{M-1}.py, each with K functions f{m}_{k}. A function may call functions in higher-numbered
//! modules (a call DAG). Every function has a test that calls it with its declared arity: tests/test_m{m}.py.
//! run_tests.py is a tiny dependency-free runner. Ground truth is the hidden oracle (`harness`, outside the repository).
//!
//! Tasks pick a target function by Zipf(s) and are `signature` (add a required parameter, update the callers), `caller`
//! (add a new function in a lower module that calls the target) or `body` (change a constant). Profile `hot`: long
//! `sweep`s of the hot module m0 among short `body` edits. The long workload (`generate_long`): `feature` tasks that
//! call a helper, and `disruptor`s that change it.

use serde_json::{json, Value};

use crate::prng::{zipf, Prng};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Mixed,
    Hot,
}

#[derive(Debug, Clone)]
pub struct WorkloadParams {
    pub seed: f64,
    pub modules: usize,
    pub funcs_per_module: usize,
    pub tasks: usize,
    /// Zipf skew over target functions.
    pub skew: f64,
    pub p_signature: f64,
    pub p_caller: f64,
    pub profile: Profile,
    /// hot: long sweep tasks first (default 1), and the share of short tasks that edit the hot module (default 0.75).
    pub sweeps: Option<usize>,
    pub hot_share: Option<f64>,
    /// Seconds each run of the visible suite (run_tests.py) takes. Default 0.
    pub test_seconds: Option<f64>,
    /// Fraction of the functions whose test is in the visible suite (tests/). Default 1.
    pub coverage: Option<f64>,
}

impl WorkloadParams {
    /// DEFAULT_PARAMS with this seed and skew.
    pub fn new(seed: f64, skew: f64) -> WorkloadParams {
        WorkloadParams {
            seed,
            skew,
            modules: DEFAULT_MODULES,
            funcs_per_module: DEFAULT_FUNCS,
            tasks: DEFAULT_TASKS,
            p_signature: DEFAULT_P_SIGNATURE,
            p_caller: DEFAULT_P_CALLER,
            profile: Profile::Mixed,
            sweeps: None,
            hot_share: None,
            test_seconds: None,
            coverage: None,
        }
    }
}

/// DEFAULT_PARAMS.
pub const DEFAULT_MODULES: usize = 4;
pub const DEFAULT_FUNCS: usize = 4;
pub const DEFAULT_TASKS: usize = 8;
pub const DEFAULT_P_SIGNATURE: f64 = 0.3;
pub const DEFAULT_P_CALLER: f64 = 0.4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    Signature,
    Caller,
    Body,
    Sweep,
    Feature,
    Disruptor,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Signature => "signature",
            TaskKind::Caller => "caller",
            TaskKind::Body => "body",
            TaskKind::Sweep => "sweep",
            TaskKind::Feature => "feature",
            TaskKind::Disruptor => "disruptor",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Param,
    Rename,
    Return,
    /// Text workloads (text.rs): rename a section heading of a page, restructure the section (its text moves under a
    /// new subsection), rename a setting's key, or move the key into a nested object.
    RenameHeading,
    SplitSection,
    RenameKey,
    NestKey,
}

pub const CHANGES: [Change; 3] = [Change::Param, Change::Rename, Change::Return];

impl Change {
    pub fn as_str(self) -> &'static str {
        match self {
            Change::Param => "param",
            Change::Rename => "rename",
            Change::Return => "return",
            Change::RenameHeading => "rename-heading",
            Change::SplitSection => "split-section",
            Change::RenameKey => "rename-key",
            Change::NestKey => "nest-key",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: usize,
    pub kind: TaskKind,
    /// Target function, e.g. "f2_1", and its module index (-1 in the long workload).
    pub target: String,
    pub target_module: i64,
    /// For `caller`: the module that gets the new calling function.
    pub caller_module: Option<usize>,
    /// Deterministic per-task constant (body edits, new function names).
    pub salt: u64,
    /// `caller` with coverage < 1: the new function gets no test in the visible suite.
    pub untested: bool,
    /// Long workload: the helper's number (pkg/h<n>.py), the feature's modules, and the disruptor's change.
    pub helper: Option<usize>,
    pub modules: Option<Vec<usize>>,
    pub change: Option<Change>,
    /// Long workload with --revise: the disruptor changes its helper a second time.
    pub revise: bool,
    /// Text workloads (text.rs): what the feature's units use of its target, an area (`target` is the area's name):
    /// `Docs` pages that link to the area's section and name its setting, or Python modules that read the setting
    /// (`Config`). None: a helper function (the long workload).
    pub uses: Option<Uses>,
}

/// What a text workload's feature uses of its area (see [`Task::uses`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uses {
    Docs,
    Config,
}

impl Uses {
    pub fn as_str(self) -> &'static str {
        match self {
            Uses::Docs => "docs",
            Uses::Config => "config",
        }
    }
}

impl Task {
    /// The task as the TypeScript bench writes it (its object's keys, in order).
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("id".into(), Value::from(self.id));
        m.insert("kind".into(), Value::from(self.kind.as_str()));
        m.insert("target".into(), Value::from(self.target.clone()));
        m.insert("targetModule".into(), Value::from(self.target_module));
        m.insert("callerModule".into(), self.caller_module.map_or(Value::Null, Value::from));
        m.insert("salt".into(), Value::from(self.salt));
        if let Some(h) = self.helper {
            m.insert("helper".into(), Value::from(h));
        }
        if let Some(ms) = &self.modules {
            m.insert("modules".into(), Value::from(ms.clone()));
        }
        if let Some(c) = self.change {
            m.insert("change".into(), Value::from(c.as_str()));
        }
        if self.revise {
            m.insert("revise".into(), Value::from(true));
        }
        if self.untested {
            m.insert("untested".into(), Value::from(true));
        }
        if let Some(u) = self.uses {
            m.insert("uses".into(), Value::from(u.as_str()));
        }
        Value::Object(m)
    }

    pub fn new(id: usize, kind: TaskKind, target: String, target_module: i64, caller_module: Option<usize>, salt: u64) -> Task {
        Task { id, kind, target, target_module, caller_module, salt, untested: false, helper: None, modules: None, change: None, revise: false, uses: None }
    }
}

#[derive(Debug, Clone)]
pub struct Workload {
    pub params: WorkloadParams,
    /// The repository the agents get, with the visible suite (in the TypeScript object's order).
    pub files: Vec<(String, String)>,
    /// The functions whose test is in the visible suite.
    pub visible_tests: Vec<String>,
    /// Files for the harness only: `oracle.py`, `visible.py` (and `goals.py` in the long workload).
    pub harness: Vec<(String, String)>,
    pub tasks: Vec<Task>,
}

pub fn fname(m: usize, k: usize) -> String {
    format!("f{m}_{k}")
}

pub fn module_source(m: usize, big_m: usize, mut body: impl FnMut(usize) -> String, k_count: usize) -> String {
    let imports: Vec<String> = (0..big_m.saturating_sub(m + 1)).map(|i| format!("m{}", m + 1 + i)).collect();
    let mut lines = vec![format!("# module m{m}")];
    if !imports.is_empty() {
        lines.push(format!("from pkg import {}", imports.join(", ")));
    }
    for k in 0..k_count {
        lines.push(String::new());
        lines.push(String::new());
        lines.push(format!("def {}(x):", fname(m, k)));
        lines.push(format!("    {}", body(k)));
    }
    format!("{}\n", lines.join("\n"))
}

pub fn test_source(m: usize, k_count: usize, keep: impl Fn(usize) -> bool) -> String {
    let mut lines = vec![format!("from pkg import m{m}")];
    for k in 0..k_count {
        if keep(k) {
            let f = fname(m, k);
            lines.push(String::new());
            lines.push(String::new());
            lines.push(format!("def test_{f}():"));
            lines.push(format!("    assert isinstance(m{m}.{f}(1), int)"));
        }
    }
    format!("{}\n", lines.join("\n"))
}

pub const RUNNER: &str = r#"# Dependency-free test runner: imports tests/test_*.py and calls every test_* function.
import importlib.util, pathlib, sys, traceback

sys.path.insert(0, str(pathlib.Path(__file__).parent))
failed = passed = 0
for path in sorted(pathlib.Path(__file__).parent.joinpath("tests").glob("test_*.py")):
    try:
        spec = importlib.util.spec_from_file_location(path.stem, path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
    except Exception:
        failed += 1
        print(f"ERROR importing {path.name}:", traceback.format_exc(limit=1).strip().splitlines()[-1])
        continue
    for name in sorted(n for n in dir(mod) if n.startswith("test_")):
        try:
            getattr(mod, name)()
            passed += 1
        except Exception as e:
            failed += 1
            print(f"FAIL {path.name}::{name}: {type(e).__name__}: {e}")
print(f"{passed} passed, {failed} failed")
sys.exit(1 if failed else 0)
"#;

/// The runner. `test_seconds` > 0 makes every run sleep that long first; `root_from_argv`: the harness's copy, which
/// tests the repository given as its argument.
pub fn runner_source(test_seconds: f64, root_from_argv: bool) -> String {
    let mut src = RUNNER.to_string();
    if root_from_argv {
        src = src.replace("pathlib.Path(__file__).parent", "pathlib.Path(sys.argv[1]).resolve()");
    }
    if test_seconds > 0.0 {
        src = src.replacen(
            "import importlib.util, pathlib, sys, traceback\n",
            &format!(
                "import importlib.util, pathlib, sys, time, traceback\n\ntime.sleep({})  # the suite takes this long\n",
                mascc_stig_core::json::js_number(test_seconds)
            ),
            1,
        );
    }
    src
}

/// The hidden oracle: every function in pkg/m*.py called with its declared arity (workload.ts oracleSource).
pub fn oracle_source(big_m: usize, k_count: usize) -> String {
    let mut expected = serde_json::Map::new();
    for m in 0..big_m {
        expected.insert(format!("m{m}"), Value::from((0..k_count).map(|k| fname(m, k)).collect::<Vec<_>>()));
    }
    let expected = mascc_stig_core::json::stringify(&Value::Object(expected));
    format!(
        r#"# Hidden oracle: calls every function in pkg/ of the repository given as argument with its declared arity.
import importlib, inspect, pathlib, sys, traceback

root = pathlib.Path(sys.argv[1]).resolve()
sys.path.insert(0, str(root))
EXPECTED = {expected}
REQUIRED = (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
failed = passed = 0
modules = sorted(set(EXPECTED) | {{p.stem for p in root.joinpath("pkg").glob("m*.py")}})
for name in modules:
    try:
        mod = importlib.import_module(f"pkg.{{name}}")
    except Exception:
        failed += 1
        print(f"ERROR importing test_{{name}}.py:", traceback.format_exc(limit=1).strip().splitlines()[-1])
        continue
    defined = {{n for n, f in vars(mod).items() if inspect.isfunction(f) and f.__module__ == mod.__name__}}
    for fn in sorted(set(EXPECTED.get(name, [])) | defined):
        try:
            f = getattr(mod, fn)
            n = sum(1 for p in inspect.signature(f).parameters.values() if p.kind in REQUIRED and p.default is p.empty)
            assert isinstance(f(*[1] * n), int)
            passed += 1
        except Exception as e:
            failed += 1
            print(f"FAIL test_{{name}}.py::test_{{fn}}: {{type(e).__name__}}: {{e}}")
print(f"{{passed}} passed, {{failed}} failed")
sys.exit(1 if failed else 0)
"#
    )
}

/// `Math.round`: halves round toward +infinity.
pub(crate) fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// The functions with a test in the visible suite: a seeded choice of round(coverage × all).
pub fn visible_tests(seed: f64, big_m: usize, k_count: usize, coverage: Option<f64>) -> Result<Vec<String>, String> {
    let coverage = coverage.unwrap_or(1.0);
    let all: Vec<String> = (0..big_m * k_count).map(|g| fname(g / k_count, g % k_count)).collect();
    if coverage >= 1.0 {
        return Ok(all);
    }
    if coverage.is_nan() || coverage < 0.0 {
        return Err(format!("coverage must be between 0 and 1, got {}", mascc_stig_core::json::js_number(coverage)));
    }
    let mut rand = Prng::new(seed * 6007.0 + 101.0);
    let mut order = all.clone();
    for i in (1..order.len()).rev() {
        let j = (rand.next() * (i + 1) as f64).floor() as usize;
        order.swap(i, j);
    }
    let n = js_round(coverage * all.len() as f64) as usize;
    let keep: std::collections::HashSet<&String> = order[..n.min(order.len())].iter().collect();
    Ok(all.iter().filter(|f| keep.contains(f)).cloned().collect())
}

pub(crate) fn check_test_seconds(p: &WorkloadParams) -> Result<(), String> {
    let t = p.test_seconds.unwrap_or(0.0);
    if t.is_nan() || t < 0.0 {
        return Err(format!("testSeconds must be at least 0, got {}", mascc_stig_core::json::js_number(t)));
    }
    Ok(())
}

pub(crate) fn base_files(p: &WorkloadParams) -> Vec<(String, String)> {
    vec![
        ("pkg/__init__.py".into(), String::new()),
        ("run_tests.py".into(), runner_source(p.test_seconds.unwrap_or(0.0), false)),
        (".gitignore".into(), "__pycache__/\n*.pyc\n".into()),
    ]
}

pub(crate) fn rand_int(rand: &mut Prng, n: f64) -> u64 {
    (rand.next() * n).floor() as u64
}

pub fn generate(params: &WorkloadParams) -> Result<Workload, String> {
    let mut rand = Prng::new(params.seed * 7919.0 + 17.0);
    let (big_m, k_count) = (params.modules, params.funcs_per_module);
    check_test_seconds(params)?;
    let visible = visible_tests(params.seed, big_m, k_count, params.coverage)?;
    let mut files = base_files(params);
    let harness = vec![("oracle.py".to_string(), oracle_source(big_m, k_count)), ("visible.py".to_string(), runner_source(0.0, true))];
    for m in 0..big_m {
        let src = module_source(
            m,
            big_m,
            |_k| {
                let c = 1 + rand_int(&mut rand, 9.0);
                if m + 1 < big_m && rand.next() < 0.4 {
                    let j = m + 1 + rand_int(&mut rand, (big_m - m - 1) as f64) as usize;
                    let l = rand_int(&mut rand, k_count as f64) as usize;
                    return format!("return m{j}.{}(x) + {c}", fname(j, l));
                }
                format!("return x + {c}")
            },
            k_count,
        );
        files.push((format!("pkg/m{m}.py"), src));
        files.push((format!("tests/test_m{m}.py"), test_source(m, k_count, |k| visible.contains(&fname(m, k)))));
    }
    let mut tasks = Vec::new();
    let mut trand = Prng::new(params.seed * 104729.0 + params.skew * 1000.0 + 3.0);
    if params.profile == Profile::Hot {
        let sweeps = params.sweeps.unwrap_or(1);
        for id in 0..params.tasks {
            let salt = rand_int(&mut trand, 1e6);
            if id < sweeps {
                tasks.push(Task::new(id, TaskKind::Sweep, "m0".into(), 0, None, salt));
                continue;
            }
            let hot = trand.next() < params.hot_share.unwrap_or(0.75) || big_m == 1;
            let m = if hot { 0 } else { 1 + rand_int(&mut trand, (big_m - 1) as f64) as usize };
            let k = if hot { zipf(&mut trand, k_count, params.skew) } else { rand_int(&mut trand, k_count as f64) as usize };
            tasks.push(Task::new(id, TaskKind::Body, fname(m, k), m as i64, None, salt));
        }
    } else {
        for id in 0..params.tasks {
            let g = big_m * k_count - 1 - zipf(&mut trand, big_m * k_count, params.skew);
            let target_module = g / k_count;
            let target = fname(target_module, g % k_count);
            let u = trand.next();
            let mut kind = if u < params.p_signature {
                TaskKind::Signature
            } else if u < params.p_signature + params.p_caller {
                TaskKind::Caller
            } else {
                TaskKind::Body
            };
            if kind == TaskKind::Caller && target_module == 0 {
                kind = TaskKind::Body;
            }
            let caller_module = (kind == TaskKind::Caller).then(|| rand_int(&mut trand, target_module as f64) as usize);
            let salt = rand_int(&mut trand, 1e6);
            tasks.push(Task::new(id, kind, target, target_module as i64, caller_module, salt));
        }
    }
    untested(&mut tasks, params);
    Ok(Workload { params: params.clone(), files, visible_tests: visible, harness, tasks })
}

/// coverage < 1: mark the caller tasks whose new function gets no visible test (one draw per task).
fn untested(tasks: &mut [Task], params: &WorkloadParams) {
    let coverage = params.coverage.unwrap_or(1.0);
    if coverage >= 1.0 {
        return;
    }
    let mut rand = Prng::new(params.seed * 7121.0 + 59.0);
    for t in tasks.iter_mut() {
        if !(rand.next() < coverage || t.kind != TaskKind::Caller) {
            t.untested = true;
        }
    }
}

// ---- The long workload (`--workload long` in the live bench) ----

#[derive(Debug, Clone)]
pub struct LongParams {
    /// Feature tasks (default 3), modules per feature task (default 5), disruptor tasks (default 2, at most `features`).
    pub features: usize,
    pub feature_modules: usize,
    pub disruptors: usize,
    /// --revise: the probability that a disruptor changes its helper a second time.
    pub revise: Option<f64>,
}

/// The workloads of the live bench (and the sim): the default one, and the long ones (features and disruptors): `long`
/// (Python helpers), `text` (pages and settings, text.rs) and `mixed` (both, with a pair that crosses).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Variant {
    #[default]
    Long,
    Text,
    Mixed,
}

impl Variant {
    pub fn as_str(self) -> &'static str {
        match self {
            Variant::Long => "long",
            Variant::Text => "text",
            Variant::Mixed => "mixed",
        }
    }

    pub fn parse(s: &str) -> Option<Variant> {
        match s {
            "long" => Some(Variant::Long),
            "text" => Some(Variant::Text),
            "mixed" => Some(Variant::Mixed),
            _ => None,
        }
    }

    /// The sizes `--features`, `--feature-modules` and `--disruptors` default to.
    pub fn defaults(self) -> LongParams {
        match self {
            Variant::Long => DEFAULT_LONG,
            Variant::Text => crate::text::DEFAULT_TEXT,
            Variant::Mixed => crate::text::DEFAULT_MIXED,
        }
    }

    /// The workload of this variant.
    pub fn generate(self, params: &WorkloadParams, long: &LongParams) -> Result<LongWorkload, String> {
        match self {
            Variant::Long => generate_long(params, long),
            Variant::Text => crate::text::generate_text(params, long, false),
            Variant::Mixed => crate::text::generate_text(params, long, true),
        }
    }
}

pub const DEFAULT_LONG: LongParams = LongParams { features: 3, feature_modules: 5, disruptors: 2, revise: None };

/// A known pair: the disruptor changes the helper the feature calls.
#[derive(Debug, Clone)]
pub struct Pair {
    pub disruptor: usize,
    pub feature: usize,
    pub helper: String,
    pub change: Change,
    pub revised: bool,
}

pub fn renamed(helper: &str) -> String {
    format!("{helper}_v2")
}

pub fn renamed_again(helper: &str) -> String {
    format!("{helper}_v3")
}

/// How long a revising disruptor waits after its first change before the second (--revise).
pub const REVISE_DELAY_S: u64 = 20;

/// The second change of a revising disruptor, by the kind of the first.
pub fn revision(target: &str, change: Option<Change>) -> String {
    let h = target;
    match change {
        Some(Change::Param) => format!(
            "rename the parameter scale of {h} to factor (keep what it returns the same). Calls that pass it by position need no change; update any call that passes scale by name."
        ),
        Some(Change::Rename) => format!(
            "rename the function {} to {}. Then update every call to {} in the repository (pkg/ and tests/) to call {}.",
            renamed(h),
            renamed_again(h),
            renamed(h),
            renamed_again(h)
        ),
        _ => format!(
            "change the function {h} to return a dict {{\"value\": value, \"x\": x}} instead of the pair (value, x). Then update every call to {h} in the repository (pkg/ and tests/) to use {h}.{h}(...)[\"value\"] instead of {h}.{h}(...)[0]."
        ),
    }
}

fn goals_source(tasks: &[Task]) -> String {
    let goals: Vec<Value> = tasks
        .iter()
        .map(|t| {
            json!({
                "id": t.id, "kind": t.kind.as_str(), "helper": t.target, "modules": t.modules.clone().unwrap_or_default(),
                "change": t.change.map(Change::as_str), "revise": t.revise,
            })
        })
        .collect();
    let inner = mascc_stig_core::json::stringify(&Value::from(goals));
    let lit = mascc_stig_core::json::quote(&inner);
    format!(
        r#"# Hidden goal check: is each task's change on the repository given as argument? Prints {{"<task id>": true|false}}.
import importlib, inspect, json, pathlib, sys

root = pathlib.Path(sys.argv[1]).resolve()
sys.path.insert(0, str(root))
GOALS = json.loads({lit})
REQUIRED = (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
out = {{}}
for g in GOALS:
    try:
        if g["kind"] == "feature":
            ok = all(callable(getattr(importlib.import_module(f"pkg.m{{a}}"), f"feat{{g['id']}}_{{a}}", None)) for a in g["modules"])
        else:
            mod = importlib.import_module(f"pkg.{{g['helper']}}")
            # A revised disruptor (--revise) is judged by its final version.
            if g["change"] == "rename":
                name = g["helper"] + ("_v3" if g["revise"] else "_v2")
                ok = callable(getattr(mod, name, None)) and not hasattr(mod, g["helper"]) and (not g["revise"] or not hasattr(mod, g["helper"] + "_v2"))
            elif g["change"] == "param":
                f = getattr(mod, g["helper"])
                params = inspect.signature(f).parameters
                ok = sum(1 for p in params.values() if p.kind in REQUIRED and p.default is p.empty) == 2 and (not g["revise"] or "factor" in params)
            else:
                ok = isinstance(getattr(mod, g["helper"])(1), dict if g["revise"] else tuple)
    except Exception:
        ok = False
    out[str(g["id"])] = ok
print(json.dumps(out))
"#
    )
}

/// The long workload, its parameters and its known pairs.
#[derive(Debug, Clone)]
pub struct LongWorkload {
    pub workload: Workload,
    pub long: LongParams,
    pub pairs: Vec<Pair>,
}

pub(crate) fn shuffle<T: Clone>(rand: &mut Prng, xs: &[T]) -> Vec<T> {
    let mut o = xs.to_vec();
    for i in (1..o.len()).rev() {
        let j = (rand.next() * (i + 1) as f64).floor() as usize;
        o.swap(i, j);
    }
    o
}

pub fn generate_long(params: &WorkloadParams, long: &LongParams) -> Result<LongWorkload, String> {
    let (f_count, k, d_count) = (long.features, long.feature_modules, long.disruptors);
    if !(f_count >= 1 && k >= 1 && d_count <= f_count) {
        return Err(format!(
            "long workload: need features >= 1, feature-modules >= 1 and 0 <= disruptors <= features (got {f_count}, {k}, {d_count})"
        ));
    }
    check_test_seconds(params)?;
    let mut rand = Prng::new(params.seed * 15485863.0 + (f_count * 101 + k * 11 + d_count + 5) as f64);
    let helper_of = shuffle(&mut rand, &(0..f_count).collect::<Vec<_>>());
    let big_m = f_count * k;
    let p = WorkloadParams {
        modules: big_m,
        funcs_per_module: 2,
        tasks: f_count + d_count,
        skew: 0.0,
        p_signature: 0.0,
        p_caller: 0.0,
        profile: Profile::Mixed,
        ..params.clone()
    };
    let visible = visible_tests(params.seed, big_m, 2, params.coverage)?;
    let mut files = base_files(params);
    for n in 0..f_count {
        files.push((format!("pkg/h{n}.py"), format!("# helper h{n}\n\n\ndef h{n}(x):\n    return x + {}\n", 1 + rand_int(&mut rand, 9.0))));
    }
    for (j, &hj) in helper_of.iter().enumerate() {
        let h = format!("h{hj}");
        for i in 0..k {
            let a = j * k + i;
            let c0 = 1 + rand_int(&mut rand, 9.0);
            let c1 = 1 + rand_int(&mut rand, 9.0);
            let src = [
                format!("# module m{a}"),
                format!("from pkg import {h}"),
                String::new(),
                String::new(),
                format!("def {}(x):", fname(a, 0)),
                format!("    return {h}.{h}(x) + {c0}"),
                String::new(),
                String::new(),
                format!("def {}(x):", fname(a, 1)),
                format!("    return x + {c1}"),
            ];
            files.push((format!("pkg/m{a}.py"), format!("{}\n", src.join("\n"))));
            files.push((format!("tests/test_m{a}.py"), test_source(a, 2, |kk| visible.contains(&fname(a, kk)))));
        }
    }
    let mut tasks = Vec::new();
    for (j, &hj) in helper_of.iter().enumerate() {
        let mut t = Task::new(j, TaskKind::Feature, format!("h{hj}"), -1, None, rand_int(&mut rand, 1e6));
        t.helper = Some(hj);
        t.modules = Some((0..k).map(|i| j * k + i).collect());
        tasks.push(t);
    }
    let disrupted: Vec<usize> = shuffle(&mut rand, &(0..f_count).collect::<Vec<_>>()).into_iter().take(d_count).collect();
    let kinds = shuffle(&mut rand, &CHANGES);
    let mut pairs = Vec::new();
    let p2 = long.revise.unwrap_or(0.0);
    if !((0.0..=1.0).contains(&p2)) {
        return Err(format!("--revise must be between 0 and 1, got {}", mascc_stig_core::json::js_number(p2)));
    }
    let mut rrand = Prng::new(params.seed * 7907.0 + (f_count * 13 + d_count + 11) as f64);
    for (d, &j) in disrupted.iter().enumerate() {
        let id = f_count + d;
        let change = kinds[d % kinds.len()];
        let revise = rrand.next() < p2;
        let mut t = Task::new(id, TaskKind::Disruptor, format!("h{}", helper_of[j]), -1, None, rand_int(&mut rand, 1e6));
        t.helper = Some(helper_of[j]);
        t.change = Some(change);
        t.revise = revise;
        tasks.push(t);
        pairs.push(Pair { disruptor: id, feature: j, helper: format!("h{}", helper_of[j]), change, revised: revise });
    }
    let harness = vec![
        ("oracle.py".to_string(), oracle_source(big_m, 2)),
        ("visible.py".to_string(), runner_source(0.0, true)),
        ("goals.py".to_string(), goals_source(&tasks)),
    ];
    Ok(LongWorkload { workload: Workload { params: p, files, visible_tests: visible, harness, tasks }, long: long.clone(), pairs })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(xs: &[(String, String)]) -> Value {
        Value::from(xs.iter().map(|(k, v)| Value::from(vec![k.clone(), v.clone()])).collect::<Vec<_>>())
    }

    fn view(w: &Workload, p: Option<&[Pair]>) -> Value {
        json!({
            "files": pairs(&w.files), "harness": pairs(&w.harness), "visibleTests": w.visible_tests,
            "tasks": w.tasks.iter().map(Task::to_json).collect::<Vec<_>>(),
            "pairs": p.map(|ps| ps.iter().map(|p| {
                let mut v = json!({ "disruptor": p.disruptor, "feature": p.feature, "helper": p.helper, "change": p.change.as_str() });
                if p.revised { v["revised"] = Value::from(true); }
                v
            }).collect::<Vec<_>>()),
        })
    }

    /// tests/fixtures/workloads.json: the TypeScript bench's workloads for these parameters (frozen: that bench was
    /// removed, so nothing regenerates the fixture).
    #[test]
    fn workloads_are_the_typescript_ones() {
        let want: Value = serde_json::from_str(include_str!("../tests/fixtures/workloads.json")).unwrap();
        let p = |seed: f64, skew: f64| WorkloadParams::new(seed, skew);
        let cases: Vec<(&str, Value)> = vec![
            ("mixed-1-0", view(&generate(&p(1.0, 0.0)).unwrap(), None)),
            ("mixed-2-0.8", view(&generate(&p(2.0, 0.8)).unwrap(), None)),
            ("mixed-3-1.5-cov", view(&generate(&WorkloadParams { tasks: 12, coverage: Some(0.5), test_seconds: Some(2.5), ..p(3.0, 1.5) }).unwrap(), None)),
            (
                "hot-1-0.8",
                view(
                    &generate(&WorkloadParams { tasks: 24, funcs_per_module: 6, profile: Profile::Hot, sweeps: Some(1), hot_share: Some(0.75), ..p(1.0, 0.8) })
                        .unwrap(),
                    None,
                ),
            ),
            ("long-4", {
                let l = generate_long(&p(4.0, 0.0), &LongParams { revise: Some(0.5), ..DEFAULT_LONG }).unwrap();
                view(&l.workload, Some(&l.pairs))
            }),
        ];
        for (name, got) in cases {
            assert_eq!(got, want[name], "{name}");
        }
    }

    #[test]
    fn coverage_out_of_range_fails() {
        assert_eq!(visible_tests(1.0, 2, 2, Some(-1.0)).unwrap_err(), "coverage must be between 0 and 1, got -1");
        assert_eq!(visible_tests(1.0, 2, 2, Some(0.5)).unwrap().len(), 2);
    }
}
