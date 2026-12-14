//! Experiment B: live agents. The replay workload (workload.rs), but each task is a natural-language
//! prompt run by a real Claude Code or Codex agent in its own workspace, with mascc's hooks installed. Integration,
//! ground truth (the hidden oracle suite, kept outside every workspace) and recovery follow sim.rs's per-task mode; what
//! replay can't measure is added: tokens and cost per task, Bash use, and a probe of each rejection (would it have
//! broken main?). Two controls run without mascc at all: `none` merges each finished task with `git merge`; `none+ci`
//! first runs the tests on the merged result, as a merge queue would.
//!
//! ```text
//! mascc-bench live --dry-run [--tasks 12] [--seeds 1,2,3] [--skew 0.8]      prompts, commands and run order, no model
//! mascc-bench live --workload long --conditions none,warn+check --seeds 1,2,3   wasted work and time to awareness
//! mascc-bench live --report results/a                                    rebuild report.md, no agents (= mascc-bench report)
//! mascc-bench live --merge results/a,results/b --out results/both        one report, a section per agent
//! ```
//!
//! `--bin <mascc executable>`: every mascc command of the run, the agents' hooks (from `<bin> setup --print`), the git
//! hooks and the `mascc` on the agents' PATH run it. Default: this checkout's target/release/mascc.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::live_agent::{agent_command, run_agent, Agent, AgentConfig, AgentJob, AgentRun, RunKind, ALLOWLIST_VERSION, LONG_TOOLS, PEEK_TOOLS};
use crate::live_report::{self as report, fixed, js_num, js_slice, num};
use crate::prng::Prng;
use crate::sim::{self, failure_from, git, git_ok, resolve_add_add, Condition, Failure, Reaction, Run, RunConfig};
use crate::transcripts::{find_warning, hook_timed_out, hook_timeout_ms, next_agent_text};
use crate::waste::{exposure, pair_awareness, wasted_work, AwarenessEvent, AwarenessKind, Order, PairTimes};
use crate::workload::{generate, renamed, renamed_again, revision, Change, LongParams, Pair, Task, TaskKind, Variant, Workload, WorkloadParams, DEFAULT_LONG, REVISE_DELAY_S};

// ---------------------------------------------------------------- conditions

fn cond(name: &str, notify: bool, si_gate: bool, ci_checks: bool) -> Condition {
    Condition { name: name.into(), notify, si_gate, ci_checks, leases: false, uncommitted: false, sync: None }
}

/// The no-mascc controls. Not in sim.rs's conditions: replay has no way to run without mascc.
pub fn controls() -> Vec<Condition> {
    vec![cond("none", false, false, false), cond("none+ci", false, false, true)]
}

/// Every live condition: sim.rs's, warn+uncommitted (warn+check with the peek sentence in warnings and `mascc diff
/// --uncommitted` for the agents), warn+sync (mascc brings main in itself: automation.sync auto), and the controls.
pub fn live_conditions() -> Vec<Condition> {
    let mut v = sim::conditions();
    v.push(Condition { uncommitted: true, ..cond("warn+uncommitted", true, true, false) });
    v.push(sim::warn_sync());
    v.extend(controls());
    v
}

pub fn live_condition(name: &str) -> Option<Condition> {
    live_conditions().into_iter().find(|c| c.name == name)
}

pub fn uses_mascc(c: &Condition) -> bool {
    !report::CONTROL_NAMES.contains(&c.name.as_str())
}

// ---------------------------------------------------------------- prompts

const RULES: &str = "Work only in this directory. Do not commit and do not run git commands that change anything; just leave your changes in the files. When you are done, run `python3 run_tests.py` once and stop.";
const SYNC: &str = "Other agents work on the same repository at the same time, and their work lands on the main branch. If you learn that main has changed in a way that affects your work, you can bring main into this directory with `git merge --autostash main` (it keeps your uncommitted changes), then go on.";

fn long_rules() -> String {
    format!("Work only in this directory. Do not commit, and do not run git commands that change anything except that merge; just leave your changes in the files. {SYNC}")
}

pub fn prompt(t: &Task) -> String {
    if let Some(p) = crate::text::prompt(t, &long_rules(), REVISE_DELAY_S) {
        return p;
    }
    let m = format!("pkg/m{}.py", t.target_module);
    let h = &t.target;
    match t.kind {
        TaskKind::Feature => {
            let ms = t.modules.clone().unwrap_or_default();
            let c = t.salt % 9 + 1;
            let list = ms.iter().map(|a| format!("pkg/m{a}.py")).collect::<Vec<_>>().join(", ");
            format!(
                "This task has several steps. Add a function to each of these {n} modules, one module at a time, in this order: {list}. \
Each new function returns twice the value of the helper function {h} (in pkg/{h}.py) for x, plus {c}: call {h}.{h} with x in the way its current \
definition requires (read pkg/{h}.py first: check its parameters and what it returns), so that the new function returns an int. \
For each module pkg/m<a>.py in turn: (1) at the end of pkg/m<a>.py, add the function feat{id}_<a>(x); (2) at the end of tests/test_m<a>.py, add a test \
test_feat{id}_<a>() that asserts isinstance(m<a>.feat{id}_<a>(1), int), like the existing tests; (3) run `python3 run_tests.py` and fix what fails \
before you go on to the next module. {rules} When all {n} modules are done, stop.",
                n = ms.len(),
                id = t.id,
                rules = long_rules()
            )
        }
        TaskKind::Disruptor => {
            let what = match t.change {
                Some(Change::Param) => format!(
                    "add a new required parameter scale to the function {h}, after x, and multiply what it returns by scale (so {h}(x, 1) returns what {h}(x) returns now). \
Then update every call to {h} in the repository (pkg/ and tests/) to pass 1 for scale."
                ),
                Some(Change::Rename) => format!(
                    "rename the function {h} to {r} (keep the module's name). Then update every call to {h} in the repository (pkg/ and tests/) to call {r}.",
                    r = renamed(h)
                ),
                _ => format!(
                    "change the function {h} to return a pair (value, x), where value is what it returns now. Then update every call to {h} in the repository (pkg/ and tests/) \
to use the first element of the pair, {h}.{h}(...)[0]."
                ),
            };
            let again = if t.revise {
                format!(
                    " Run `python3 run_tests.py`. Then wait {d} seconds (run `python3 -c \"import time; time.sleep({d})\"`), and make a second change: {r}",
                    d = REVISE_DELAY_S,
                    r = revision(h, t.change)
                )
            } else {
                String::new()
            };
            format!("In pkg/{h}.py, {what}{again} {} When you are done, run `python3 run_tests.py` once and stop.", long_rules())
        }
        TaskKind::Body => format!(
            "In {m}, the function {h} returns an expression ending in \"+ <number>\". Change that number to {}. Do not change anything else. {RULES}",
            t.salt % 9 + 1
        ),
        TaskKind::Sweep => format!("In {m}, every function returns an expression ending in \"+ <number>\". Change each of those numbers to a different value (1-9). {RULES}"),
        TaskKind::Signature => format!(
            "In {m}, add a new required parameter to the function {h}: append it after the existing parameters, name it p<k> \
where <k> is the number of parameters it already has, and leave the body as it is. Then update every call to {h} in the \
repository (pkg/ and tests/) to pass 1 for the new parameter. {RULES}"
        ),
        TaskKind::Caller => {
            let cm = t.caller_module.unwrap_or(0);
            let g = format!("g{}_{}", t.id, t.salt % 1000);
            let test = if t.untested { String::new() } else { format!("In tests/test_m{cm}.py add a test test_{g}() that asserts isinstance(m{cm}.{g}(1), int), like the existing tests. ") };
            format!(
                "In pkg/m{cm}.py, add a new function {g}(x) that returns m{}.{h}(...) + 1, calling {h} with x \
as its first argument and 1 for each further parameter it requires (check its current signature). {test}{RULES}",
                t.target_module
            )
        }
    }
}

fn repair_prompt(t: &Task, reason: &str, findings: &[String], source: Option<&str>) -> String {
    let list = if findings.is_empty() { String::new() } else { format!("\n{}", findings.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n")) };
    format!(
        "Your earlier change for this task was not integrated, because main changed while you worked. Your branch has been rebased \
onto the new main. {} said: {reason}{list}\nRe-read the files involved and update your change so it is correct against the current code. The task was:\n{}",
        source.unwrap_or("The landing check"),
        prompt(t)
    )
}

/// The redo after a landing broke main (found by post-merge CI, then reverted): the task again, with what failed.
fn broke_prompt(t: &Task, output: &str, visible_passed: bool) -> String {
    format!(
        "An earlier attempt at this task was merged, but it broke the tests on main, so it was reverted. {}The failing test run said:\n{output}\nDo the task again, against the current code. The task was:\n{}",
        if visible_passed { "The repository's tests (python3 run_tests.py) passed, but a fuller test suite that is not in the repository failed. " } else { "" },
        prompt(t)
    )
}

/// Claude Code stops a Bash command after 2 minutes by default: with a slow suite, allow the test run its time.
pub fn bash_timeout_env(test_seconds: f64) -> Vec<(String, String)> {
    if test_seconds <= 0.0 {
        return Vec::new();
    }
    let ms = (((test_seconds * 1.25 + 60.0).ceil() * 1000.0) as u64).max(120_000).to_string();
    vec![("BASH_DEFAULT_TIMEOUT_MS".into(), ms.clone()), ("BASH_MAX_TIMEOUT_MS".into(), ms)]
}

/// How a disruptor was told about a feature's calls of its helper, from a delivered note (None: not that kind).
pub fn callers_note(kind: &str, message: &str, helper: &str) -> Option<&'static str> {
    if !message.contains(helper) {
        return None;
    }
    if kind == "write_skew" {
        return Some(if message.contains("(not landed yet) the old way") { "warning" } else { "landed" });
    }
    if kind == "refresh" && message.contains("added calls of it that use the old form") {
        return Some("sync");
    }
    None
}

/// How the agent saw the code a landing waited for, from the wait's reason.
pub fn wait_source(reason: &str) -> Option<&'static str> {
    let command = Regex::new(r"with mascc (?:peek|diff --uncommitted)").expect("regex").is_match(reason);
    let warning = reason.contains("in a warning");
    match (command, warning) {
        (true, true) => Some("both"),
        (_, true) => Some("warning"),
        (true, _) => Some("command"),
        _ => None,
    }
}

/// The text a recorded write put in: an Edit's or Write's new text from its input, else the lines the hook recorded.
pub fn write_text(input: Option<&str>, text: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(i) = input.and_then(|i| serde_json::from_str::<Value>(i).ok()) {
        for k in ["new_string", "content", "command", "input"] {
            if let Some(s) = i.get(k).and_then(Value::as_str) {
                parts.push(s.to_string());
            }
        }
        for e in i.get("edits").and_then(Value::as_array).into_iter().flatten() {
            if let Some(s) = e.get("new_string").and_then(Value::as_str) {
                parts.push(s.to_string());
            }
        }
    }
    if let Some(t) = text.filter(|t| !t.is_empty()) {
        parts.push(t.to_string());
    }
    parts.join("\n")
}

/// Does this written text call the pair's helper as the landed version requires? param: with a second argument;
/// rename: by its new name; return: with `[0]` (with --revise, the landed versions are the revised ones).
pub fn adapts_to(helper: &str, change: Change, revised: bool, text: &str) -> bool {
    let h = regex::escape(helper);
    let re = match change {
        Change::Param => format!(r"\b{h}\.{h}\([^()]*,[^()]*\)"),
        Change::Rename => format!(r"\b{h}\.{}\(", regex::escape(&if revised { renamed_again(helper) } else { renamed(helper) })),
        Change::Return if revised => format!(r#"\b{h}\.{h}\([^()]*\)\["value"\]"#),
        Change::Return => format!(r"\b{h}\.{h}\([^()]*\)\[0\]"),
        _ => return crate::text::adapts_to(helper, change, revised, text),
    };
    Regex::new(&re).expect("regex").is_match(text)
}

// ---------------------------------------------------------------- the order and the machine

/// The order of the conditions in each block. With a multiple of n blocks, the order rotates (a Latin square);
/// otherwise each block is shuffled with a seeded PRNG.
pub fn run_order(conditions: &[String], blocks: usize, seed: i64) -> (String, Vec<Vec<String>>) {
    let n = conditions.len();
    if n > 0 && blocks.is_multiple_of(n) {
        return ("latin square (rotation)".into(), (0..blocks).map(|b| (0..n).map(|i| conditions[(i + b) % n].clone()).collect()).collect());
    }
    let mut rand = Prng::new(seed as f64 * 7919.0 + 17.0);
    let orders = (0..blocks)
        .map(|_| {
            let mut o = conditions.to_vec();
            for i in (1..o.len()).rev() {
                let j = (rand.next() * (i + 1) as f64).floor() as usize;
                o.swap(i, j);
            }
            o
        })
        .collect();
    (format!("seeded shuffle (seed {seed})"), orders)
}

/// Other agents and test runs on the machine: `claude`/`codex` processes and `node --test`, except this process, its
/// children and its ancestors.
pub fn other_activity(ps: &str, me: u32) -> Vec<String> {
    let re = Regex::new(r"^\s*(\d+)\s+(\d+)\s+(.*)$").expect("regex");
    let procs: Vec<(u32, u32, String)> = ps
        .split('\n')
        .filter_map(|l| re.captures(l).map(|m| (m[1].parse().unwrap_or(0), m[2].parse().unwrap_or(0), m[3].trim().to_string())))
        .collect();
    let parent: HashMap<u32, u32> = procs.iter().map(|(p, pp, _)| (*p, *pp)).collect();
    let mut mine: HashSet<u32> = HashSet::from([me]);
    let mut p = parent.get(&me).copied();
    while let Some(x) = p.filter(|x| *x > 1 && !mine.contains(x)) {
        mine.insert(x);
        p = parent.get(&x).copied();
    }
    let mut todo = vec![me];
    while let Some(p) = todo.pop() {
        for (c, pp, _) in &procs {
            if *pp == p && mine.insert(*c) {
                todo.push(*c);
            }
        }
    }
    let node = Regex::new(r"^node(\d|$)").expect("regex");
    procs
        .iter()
        .filter(|(p, _, _)| !mine.contains(p))
        .filter(|(_, _, cmd)| {
            let words: Vec<&str> = cmd.split_whitespace().collect();
            let names: Vec<&str> = words.iter().take(2).map(|w| w.rsplit('/').next().unwrap_or(w)).collect();
            names.contains(&"claude") || names.contains(&"codex") || (names.first().is_some_and(|n| node.is_match(n)) && words.contains(&"--test"))
        })
        .map(|(p, _, cmd)| format!("{p} {}", js_slice(cmd, 0, 100)))
        .collect()
}

/// Why the machine is too busy for comparable times, or None.
pub fn busy_reason(load: f64, max_load: f64, others: &[String]) -> Option<String> {
    let mut why = Vec::new();
    if load > max_load {
        why.push(format!("load average {} is above --max-load {}", fixed(load, 2), js_num(max_load)));
    }
    if !others.is_empty() {
        why.push(format!("other agents or test runs are active:\n{}", others.iter().map(|o| format!("    {o}")).collect::<Vec<_>>().join("\n")));
    }
    (!why.is_empty()).then(|| format!("the machine is busy, so the run's times would not be comparable: {}", why.join("; ")))
}

/// os.loadavg().
pub fn loadavg() -> [f64; 3] {
    let mut l = [0.0f64; 3];
    // SAFETY: getloadavg writes at most 3 doubles into the array.
    unsafe {
        libc::getloadavg(l.as_mut_ptr(), 3);
    }
    l
}

fn check_machine(max_load: f64) -> Option<String> {
    let others = match Command::new("ps").args(["-A", "-o", "pid=,ppid=,command="]).output() {
        Ok(o) if o.status.success() => other_activity(&String::from_utf8_lossy(&o.stdout), std::process::id()),
        _ => Vec::new(),
    };
    busy_reason(loadavg()[0], max_load, &others)
}

/// Before each run: wait (up to wait_ms) until the machine is quiet, else refuse. --allow-busy skips this.
pub(crate) fn wait_for_quiet(max_load: f64, wait_ms: f64) -> Result<(), String> {
    let until = Instant::now() + Duration::from_millis(wait_ms.max(0.0) as u64);
    let mut told = false;
    while let Some(why) = check_machine(max_load) {
        let now = Instant::now();
        if now >= until {
            return Err(format!("{why}\nNot starting. Wait until they finish (--wait-busy-min), or pass --allow-busy (for dry runs and tests only)."));
        }
        if !told {
            eprintln!("{why}\nWaiting up to {} min for it to be quiet…", ((until - now).as_millis() as f64 / 60_000.0).round());
        }
        told = true;
        std::thread::sleep((until - now).min(Duration::from_secs(15)));
    }
    Ok(())
}

fn first_line(cmd: &mut Command) -> Option<String> {
    let o = cmd.output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().split('\n').next().unwrap_or("").to_string())
}

/// The versions a run used: the mascc commit of this checkout, the agent CLI, the model, the mascc executable.
pub fn versions(agent: Agent, model: &str, bin: &Path) -> Value {
    let here = mascc_conformance::checkout();
    let commit = first_line(Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&here));
    let dirty = commit.is_some() && first_line(Command::new("git").args(["status", "--porcelain", "--untracked-files=no"]).current_dir(&here)).is_some_and(|s| !s.is_empty());
    // Codex gets an empty CODEX_HOME, as for its runs: nothing may write to the user's.
    let home = (agent == Agent::Codex).then(|| tempfile::Builder::new().prefix("mascc-live-codex-version-").tempdir().ok()).flatten();
    let mut c = Command::new(agent.as_str());
    c.arg("--version");
    if let Some(h) = &home {
        c.env("CODEX_HOME", h.path());
    }
    let agent_cli = first_line(&mut c);
    let sha = fs::read(bin).map(|b| {
        use sha2::Digest;
        sha2::Sha256::digest(&b).iter().map(|x| format!("{x:02x}")).collect::<String>()
    });
    json!({
        "mascc": commit.map(|c| format!("{c}{}", if dirty { "-dirty" } else { "" })), "agent": agent.as_str(), "agentCli": agent_cli, "model": model,
        "bench": "mascc-bench (Rust)", "masccBin": {"path": bin.to_string_lossy(), "sha256": sha.unwrap_or_default()},
    })
}

/// How a condition runs, for --dry-run.
fn integration(c: &Condition, workspaces: &str) -> String {
    if !uses_mascc(c) {
        return format!("no mascc (no hooks, no store); git worktrees; {}git merge", if c.ci_checks { "merge queue (tests on the merged result), then " } else { "" });
    }
    let gate = if c.si_gate || c.ci_checks {
        let parts: Vec<&str> = [c.si_gate.then_some("landing check"), c.ci_checks.then_some("tests")].into_iter().flatten().collect();
        format!("mascc land ({})", parts.join(" + "))
    } else {
        "git merge".into()
    };
    format!(
        "mascc hooks ({}{}{}{}); {} workspaces; {gate}",
        if c.notify { "warn" } else { "record" },
        if c.leases { ", leases" } else { "" },
        if c.uncommitted { ", uncommitted: the sentence in warnings and `mascc diff --uncommitted` on the PATH" } else { "" },
        if c.sync.as_deref() == Some("auto") { ", sync: mascc merges main into a workspace when a landing concerns it" } else { "" },
        match workspaces {
            "mascc" => "mascc",
            "clone" => "clone (mascc workspace new --kind clone)",
            "mixed" => "clone and mascc",
            "sandbox" => "sandbox (mascc workspace new --kind sandbox, each behind one gateway)",
            _ => "git",
        }
    )
}

// ---------------------------------------------------------------- the workload

/// The workload of a run, with the long workload's pairs.
pub struct LiveWorkload {
    pub workload: Workload,
    pub pairs: Vec<Pair>,
    pub long: Option<LongParams>,
}

/// The workload of a run: the default one, or the long one (its sizes from `long`).
#[allow(clippy::too_many_arguments)]
pub fn live_workload(long_workload: bool, variant: Variant, long: &LongParams, seed: i64, skew: f64, tasks: usize, test_seconds: f64, coverage: f64) -> Result<LiveWorkload, String> {
    let mut p = WorkloadParams::new(seed as f64, skew);
    p.test_seconds = Some(test_seconds);
    p.coverage = Some(coverage);
    if long_workload {
        p.skew = 0.0;
        p.tasks = 0;
        let w = variant.generate(&p, long)?;
        Ok(LiveWorkload { workload: w.workload, pairs: w.pairs, long: Some(w.long) })
    } else {
        p.tasks = tasks;
        Ok(LiveWorkload { workload: generate(&p)?, pairs: Vec::new(), long: None })
    }
}

fn long_json(l: &LongParams) -> Value {
    let mut m = Map::new();
    m.insert("features".into(), json!(l.features));
    m.insert("featureModules".into(), json!(l.feature_modules));
    m.insert("disruptors".into(), json!(l.disruptors));
    if let Some(r) = l.revise {
        m.insert("revise".into(), num(Some(r)));
    }
    Value::Object(m)
}

fn pair_json(p: &Pair) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("disruptor".into(), json!(p.disruptor));
    m.insert("feature".into(), json!(p.feature));
    m.insert("helper".into(), json!(p.helper));
    m.insert("change".into(), json!(p.change.as_str()));
    if p.revised {
        m.insert("revised".into(), json!(true));
    }
    m
}

// ---------------------------------------------------------------- the command line

/// parseArgs (node:util), strict: `--name value`, `--name=value`, boolean flags.
struct Args {
    values: BTreeMap<String, String>,
    flags: HashSet<String>,
}

impl Args {
    fn parse(argv: &[String], strings: &[&str], bools: &[&str]) -> Result<Args, String> {
        let mut a = Args { values: BTreeMap::new(), flags: HashSet::new() };
        let mut i = 0;
        while i < argv.len() {
            let arg = &argv[i];
            let Some(body) = arg.strip_prefix("--") else {
                return Err(format!("Unexpected argument '{arg}'. This command does not take positional arguments"));
            };
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (body.to_string(), None),
            };
            if strings.contains(&name.as_str()) {
                let v = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        argv.get(i).cloned().ok_or_else(|| format!("Option '--{name} <value>' argument missing"))?
                    }
                };
                a.values.insert(name, v);
            } else if bools.contains(&name.as_str()) {
                if inline.is_some() {
                    return Err(format!("Option '--{name}' does not take an argument"));
                }
                a.flags.insert(name);
            } else {
                return Err(format!("Unknown option '--{name}'"));
            }
            i += 1;
        }
        Ok(a)
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.values.get(k).map(String::as_str)
    }
    fn or<'a>(&'a self, k: &str, d: &'a str) -> &'a str {
        self.get(k).unwrap_or(d)
    }
    fn flag(&self, k: &str) -> bool {
        self.flags.contains(k)
    }
}

/// `Number(s)`.
fn number(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn write_out(dir: &Path, name: &str, text: &str) -> Result<(), String> {
    fs::write(dir.join(name), text).map_err(|e| format!("{}: {e}", dir.join(name).display()))
}

fn iso_now() -> String {
    mascc_stig_core::clock::iso(now_ms() as i64)
}

fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

/// `mascc-bench report <dir> [--out <dir>]` and `--merge a,b`: report.md from saved runs, no agents.
pub fn report_main(argv: &[String]) -> Result<(), String> {
    // `report <dir>` is `live --report <dir>`.
    let mut args: Vec<String> = Vec::new();
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        if a.starts_with("--") {
            args.push(a.clone());
            if !a.contains('=') && (a == "--out" || a == "--merge" || a == "--report") {
                if let Some(v) = it.next() {
                    args.push(v.clone());
                }
            }
        } else {
            args.push("--report".into());
            args.push(a.clone());
        }
    }
    if !args.iter().any(|a| a.starts_with("--report") || a.starts_with("--merge")) {
        return Err("usage: mascc-bench report <results dir> [--out <dir>] | --merge <dir|runs.json>,… [--out <dir>]".into());
    }
    main(&args)
}

const STRINGS: [&str; 38] = [
    "seed", "seeds", "repeat", "skew", "tasks", "only", "agents", "workload", "features", "feature-modules", "disruptors", "revise", "agent", "model", "budget-usd",
    "timeout-min", "max-recoveries", "conditions", "reads", "landing", "workspaces", "trace", "bin", "max-load", "wait-busy-min", "test-seconds", "coverage", "merge",
    "report", "out", "delay", "relevance", "people", "inner", "fetch-interval", "push-interval", "max-outer", "x-unused-3",
];
const BOOLS: [&str; 6] = ["calibrate", "dry-run", "keep", "keep-transcripts", "no-keep-transcripts", "allow-busy"];

/// `mascc-bench live …` (bench/live.ts main).
pub fn main(argv: &[String]) -> Result<(), String> {
    crate::run::check_reads(argv)?;
    let strings: Vec<&str> = STRINGS.iter().copied().filter(|s| !s.starts_with("x-")).collect();
    let v = Args::parse(argv, &strings, &BOOLS)?;
    if v.get("workload") == Some("branches") && v.get("report").is_none() && v.get("merge").is_none() {
        return crate::branches::live_main(&|k| v.get(k).map(str::to_string), &|k| v.flag(k));
    }
    if let Some(src) = v.get("report") {
        if v.get("merge").is_some() {
            return Err("use --report or --merge, not both".into());
        }
        let source = mascc_stig_core::home::resolve(Path::new(src));
        let out = v.get("out").map(PathBuf::from).unwrap_or_else(|| source.clone());
        if let Some(md) = crate::branches::report_of(&source.join("runs.json"))? {
            fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            write_out(&out, "report.md", &md)?;
            println!("wrote {}/report.md (saved runs only; no agents)", out.display());
            return Ok(());
        }
        let results = report::with_denials(report::read_runs(&source.join("runs.json"))?, &source);
        fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        write_out(&out, "report.md", &report::to_markdown(&results, &[("source".into(), src.to_string())]))?;
        println!("wrote {}/report.md (saved runs only; no agents)", out.display());
        return Ok(());
    }
    if let Some(merge) = v.get("merge") {
        let mut results = Vec::new();
        for f in merge.split(',') {
            let file = if f.ends_with(".json") { PathBuf::from(f) } else { Path::new(f).join("runs.json") };
            let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
            results.extend(report::with_denials(report::read_runs(&file)?, &dir));
        }
        let out = v.get("out").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("bench/results/live-merged-{}", iso_now().replace([':', '.'], "-"))));
        fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        write_out(&out, "runs.json", &mascc_stig_core::json::pretty(&Value::Array(results.clone())))?;
        write_out(&out, "results.csv", &report::to_csv(&results))?;
        let agents = report::by_agent(&results).iter().map(|g| format!("{} ({})", g.agent, g.model)).collect::<Vec<_>>().join(", ");
        write_out(&out, "report.md", &report::to_markdown(&results, &[("merged".into(), merge.to_string()), ("agents".into(), agents)]))?;
        println!("wrote {}/{{runs.json,results.csv,report.md}}", out.display());
        return Ok(());
    }
    let agent = Agent::parse(v.or("agent", "claude")).ok_or_else(|| format!("unknown agent '{}': use claude or codex", v.or("agent", "claude")))?;
    let model = v.get("model").map(str::to_string).unwrap_or_else(|| if agent == Agent::Codex { "gpt-6-luna".into() } else { "haiku".into() });
    let workload = v.or("workload", "default");
    let variant = match workload {
        "default" => None,
        w => Some(Variant::parse(w).ok_or_else(|| format!("unknown workload '{w}': use default, long, text or mixed"))?),
    };
    let long_workload = variant.is_some();
    let variant = variant.unwrap_or_default();
    let revise = number(v.or("revise", "0"));
    if !(0.0..=1.0).contains(&revise) {
        return Err(format!("--revise must be a probability from 0 to 1, got {}", v.or("revise", "0")));
    }
    if revise > 0.0 && !long_workload {
        return Err("--revise is for --workload long, text or mixed".into());
    }
    let sizes = variant.defaults();
    let long = LongParams {
        features: number(v.get("features").unwrap_or(&sizes.features.to_string())) as usize,
        feature_modules: number(v.get("feature-modules").unwrap_or(&sizes.feature_modules.to_string())) as usize,
        disruptors: number(v.get("disruptors").unwrap_or(&sizes.disruptors.to_string())) as usize,
        revise: (revise > 0.0).then_some(revise),
    };
    if v.flag("keep-transcripts") && v.flag("no-keep-transcripts") {
        return Err("use --keep-transcripts or --no-keep-transcripts, not both".into());
    }
    let keep_transcripts = if v.flag("no-keep-transcripts") { false } else { v.flag("keep-transcripts") || agent == Agent::Codex };
    let bin = match v.get("bin") {
        Some(b) => {
            let p = mascc_stig_core::home::resolve(Path::new(b));
            let ok = fs::metadata(&p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false);
            if !ok {
                return Err(format!("--bin {b}: not an executable file"));
            }
            p
        }
        None => sim::default_bin(),
    };
    let budget_usd = number(v.or("budget-usd", "0.5"));
    let timeout_ms = (number(v.or("timeout-min", "10")) * 60_000.0) as u64;
    if v.get("seed").is_some() && v.get("seeds").is_some() {
        return Err("use --seed or --seeds, not both".into());
    }
    let seeds_text = v.get("seeds").or(v.get("seed")).unwrap_or("1");
    let seeds_f: Vec<f64> = seeds_text.split(',').map(number).collect();
    let mut distinct = seeds_f.clone();
    distinct.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    distinct.dedup();
    if seeds_f.iter().any(|x| x.fract() != 0.0 || !x.is_finite()) || distinct.len() != seeds_f.len() {
        return Err(format!("--seeds must be distinct integers: {seeds_text}"));
    }
    let seeds: Vec<i64> = seeds_f.iter().map(|x| *x as i64).collect();
    let skew = number(v.or("skew", "0.8"));
    let n_tasks = number(v.or("tasks", "12")) as usize;
    let list = |flag: &str, text: &str, ok: &dyn Fn(f64) -> bool| -> Result<Vec<f64>, String> {
        let xs: Vec<f64> = text.split(',').map(number).collect();
        let mut d = xs.clone();
        d.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        d.dedup();
        if xs.iter().any(|x| !x.is_finite() || !ok(*x)) || d.len() != xs.len() {
            return Err(format!("--{flag} must be distinct numbers in range: {text}"));
        }
        Ok(xs)
    };
    let test_seconds = list("test-seconds", v.or("test-seconds", "0"), &|x| x >= 0.0)?;
    let coverages = list("coverage", v.or("coverage", "1"), &|x| (0.0..=1.0).contains(&x))?;
    // --delay: the news delay (MASCC_TEST_NEWS_DELAY_MS), in seconds; a list is crossed with the other settings.
    let delays = list("delay", v.or("delay", "0"), &|x| x >= 0.0)?;
    let delay_given = v.get("delay").is_some();
    // --relevance: the policy's warn.relevance modes (mascc's names; the mascc under test checks them), crossed with
    // the other settings like --delay. Not given: the policy does not set it.
    let relevances: Vec<Option<String>> = match v.get("relevance") {
        None => vec![None],
        Some(text) => {
            let ms: Vec<String> = text.split(',').map(|m| m.trim().to_string()).collect();
            let mut d = ms.clone();
            d.sort();
            d.dedup();
            if ms.iter().any(|m| m.is_empty() || !m.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) || d.len() != ms.len() {
                return Err(format!("--relevance must be distinct mode names (lines, names, symbol, …): {text}"));
            }
            ms.into_iter().map(Some).collect()
        }
    };
    let relevance_given = v.get("relevance").is_some();
    let mut settings: Vec<(f64, f64, f64, Option<String>)> = Vec::new();
    for t in &test_seconds {
        for c in &coverages {
            for d in &delays {
                for m in &relevances {
                    settings.push((*t, *c, *d, m.clone()));
                }
            }
        }
    }
    let wl = live_workload(long_workload, variant, &long, seeds[0], skew, n_tasks, settings[0].0, settings[0].1)?;
    let mut only: Option<Vec<usize>> = v.get("only").map(|o| o.split(',').map(|x| number(x) as usize).collect());
    let agents = v.get("agents").map(str::to_string).unwrap_or_else(|| if long_workload { only.as_ref().map_or(wl.workload.tasks.len(), Vec::len).to_string() } else { "3".into() });
    let mut conditions: Vec<Condition> = Vec::new();
    for c in v.or("conditions", "baseline,check,warn+check").split(',') {
        let name = c.trim();
        match live_condition(name) {
            Some(x) => conditions.push(x),
            None => return Err(format!("unknown condition '{c}'")),
        }
    }
    if v.flag("calibrate") && long_workload {
        return Err("--calibrate is for the default workload; for the long one, use a small --feature-modules and --conditions".into());
    }
    if v.flag("calibrate") {
        only = Some(
            [TaskKind::Signature, TaskKind::Caller, TaskKind::Body].iter().filter_map(|k| wl.workload.tasks.iter().find(|t| t.kind == *k).map(|t| t.id)).collect(),
        );
        conditions = vec![sim::condition("check").expect("check")];
    }
    let workspaces = match v.or("workspaces", "git") {
        "worktree" => "git".to_string(),
        w @ ("git" | "mascc" | "clone" | "mixed" | "sandbox") => w.to_string(),
        w => return Err(format!("--workspaces must be git (or worktree), mascc, clone, mixed or sandbox, not {w}")),
    };
    if conditions.iter().any(|c| !uses_mascc(c)) && workspaces != "git" {
        let names: Vec<&str> = conditions.iter().filter(|c| !uses_mascc(c)).map(|c| c.name.as_str()).collect();
        return Err(format!(
            "the conditions include a no-mascc control ({}), which creates its workspaces with git, so every condition must: use --workspaces git (got --workspaces {workspaces})",
            names.join(", ")
        ));
    }
    let repeat_text = v.or("repeat", "1").to_string();
    let repeat = number(&repeat_text) as usize;
    let names: Vec<String> = conditions.iter().map(|c| c.name.clone()).collect();
    let (method, orders) = run_order(&names, repeat * settings.len() * seeds.len(), seeds[0]);
    // Blocks interleave the settings (repetition, then setting, then seed), so drift over the session spreads over all of them.
    let seeds_ref = &seeds;
    let blocks: Vec<(usize, i64, f64, f64, f64, Option<String>)> = (0..repeat)
        .flat_map(|rep| settings.iter().flat_map(move |(t, c, d, m)| seeds_ref.iter().map(move |s| (rep, *s, *t, *c, *d, m.clone()))).collect::<Vec<_>>())
        .collect();
    let mut extra: Vec<String> = Vec::new();
    if long_workload {
        extra.extend(LONG_TOOLS.iter().map(|s| s.to_string()));
    }
    let agent_cfg = AgentConfig { agent, model: model.clone(), budget_usd, timeout_ms, extra_tools: extra, keep_transcripts, ..AgentConfig::default() };
    let max_load_default = js_num(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) as f64 / 2.0);
    let max_load_text = v.get("max-load").map(str::to_string).unwrap_or(max_load_default);
    let setting_text = |t: f64, c: f64, d: f64, m: &Option<String>| {
        format!(
            "tests {} s, coverage {}{}{}",
            js_num(t),
            js_num(c),
            if delay_given { format!(", delay {} s", js_num(d)) } else { String::new() },
            m.as_ref().map(|m| format!(", relevance {m}")).unwrap_or_default()
        )
    };
    // Every mode must be one the mascc under test knows: checked before anything runs (and shown by --dry-run).
    let relevance_checks: Vec<(String, Result<(), String>)> = relevances.iter().flatten().map(|m| (m.clone(), sim::check_relevance(&bin, m))).collect();
    if v.flag("dry-run") {
        let mut o = String::new();
        if seeds.len() > 1 || settings.len() > 1 {
            o += &format!("seed {} (of {}), {}:\n", seeds[0], seeds.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", "), setting_text(settings[0].0, settings[0].1, settings[0].2, &settings[0].3));
        }
        for t in wl.workload.tasks.iter().filter(|t| only.as_ref().is_none_or(|o| o.contains(&t.id))) {
            o += &format!("t{} {}{} {}\n  {}\n\n", t.id, t.kind.as_str(), t.change.map(|c| format!(" {}", c.as_str())).unwrap_or_default(), t.target, prompt(t));
        }
        if long_workload {
            let rev = match long.revise {
                Some(r) => format!(", revise {} (a revised disruptor changes its target again {REVISE_DELAY_S} s after its first change)", js_num(r)),
                None => String::new(),
            };
            o += &format!("{} workload: {} features × {} {}, {} disruptors{rev}; known pairs (disruptor → feature):\n", variant.as_str(), long.features, long.feature_modules, if variant == Variant::Text { "pages" } else { "modules or pages" }, long.disruptors);
            for seed in &seeds {
                let w = live_workload(true, variant, &long, *seed, skew, n_tasks, 0.0, 1.0)?;
                let ps: Vec<String> =
                    w.pairs.iter().map(|p| format!("t{} {}{} {} → t{}", p.disruptor, p.change.as_str(), if p.revised { " (revised)" } else { "" }, p.helper, p.feature)).collect();
                o += &format!("  seed {seed}: {}\n", if ps.is_empty() { "none".into() } else { ps.join("; ") });
            }
        }
        if agent == Agent::Codex {
            o += "CODEX_HOME=<temporary directory with a private auth.json copy and, when enabled, mascc hooks.json>\n";
        }
        for c in &conditions {
            o += &format!(
                "  {:<12} {}{}\n",
                c.name,
                integration(c, &workspaces),
                if uses_mascc(c) && c.notify { "; git hooks (mascc setup --git-hooks: check --all --warn after merges)" } else { "" }
            );
            let mut cfg = agent_cfg.clone();
            if c.uncommitted {
                cfg.extra_tools.extend(PEEK_TOOLS.iter().map(|s| s.to_string()));
            }
            let dirs: Vec<String> = if agent == Agent::Codex { vec!["<git common dir>".into(), "<workspace git dir>".into()] } else { Vec::new() };
            let (cmd, args) = agent_command(&cfg, uses_mascc(c).then_some("<hooks.json>"), "<prompt>", &dirs);
            o += &format!("    {cmd} {}\n", args.join(" "));
        }
        if agent == Agent::Codex {
            o += "Codex: no dollar budget or reported dollar cost; timeout applies; input tokens include cached input. Hooks disabled for none/none+ci.\n";
        }
        o += &if keep_transcripts {
            format!(
                "transcripts: kept ({}) in <out>/transcripts/<condition>-seed<k>-t<task>-<attempt>.jsonl\n",
                if agent == Agent::Codex { "each run's rollout files, copied from its CODEX_HOME" } else { "stream-json" }
            )
        } else {
            "transcripts: not kept (--keep-transcripts to keep them)\n".to_string()
        };
        let j = |xs: &[f64]| xs.iter().map(|x| js_num(*x)).collect::<Vec<_>>().join(", ");
        o += &format!(
            "conditions: {}; workload {workload}; seeds {}; agents {agents}; repeat {repeat_text}; cli {}\n",
            names.join(", "),
            seeds.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", "),
            bin.display()
        );
        o += &format!("workload settings: test-seconds {}; coverage {}\n", j(&test_seconds), j(&coverages));
        if relevance_given {
            o += &format!("relevance (--relevance, the policy's warn.relevance): {}\n", relevances.iter().flatten().cloned().collect::<Vec<_>>().join(", "));
            for (m, ok) in &relevance_checks {
                o += &match ok {
                    Ok(()) => format!("  {m}: accepted by {}\n", bin.display()),
                    Err(e) => format!("  {m}: NOT ACCEPTED, a run would fail: {e}\n"),
                };
            }
        }
        if delay_given {
            o += &format!("news delay (--delay): {} s\n", j(&delays));
            for d in delays.iter().filter(|d| **d > 0.0) {
                o += &format!("  delay {} s: agents, hooks and mascc calls run with MASCC_TEST_NEWS_DELAY_MS={}\n", js_num(*d), delay_ms(*d));
            }
        }
        for ts in test_seconds.iter().filter(|x| **x > 0.0) {
            o += &if agent == Agent::Claude {
                format!("  test-seconds {}: Claude runs with {}\n", js_num(*ts), bash_timeout_env(*ts).iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "))
            } else {
                format!("  test-seconds {}: Codex sets its own command timeouts; check in a calibration that its test runs finish\n", js_num(*ts))
            };
        }
        let n_funcs = wl.workload.params.modules * wl.workload.params.funcs_per_module;
        for c in coverages.iter().filter(|x| **x < 1.0) {
            for seed in &seeds {
                let w = live_workload(long_workload, variant, &long, *seed, skew, n_tasks, 0.0, *c)?;
                let untested: Vec<String> =
                    w.workload.tasks.iter().filter(|t| t.untested && only.as_ref().is_none_or(|o| o.contains(&t.id))).map(|t| format!("t{}", t.id)).collect();
                o += &format!(
                    "  coverage {}, seed {seed}: {} of {n_funcs} functions keep their visible test: {}; new callers without one: {}\n",
                    js_num(*c),
                    w.workload.visible_tests.len(),
                    w.workload.visible_tests.join(" "),
                    if untested.is_empty() { "none".into() } else { untested.join(" ") }
                );
            }
        }
        o += &format!("order ({method}), one block per repetition, setting and seed:\n");
        for (b, (rep, seed, t, c, d, m)) in blocks.iter().enumerate() {
            o += &format!("  block {} (rep {}, {}, seed {seed}): {}\n", b + 1, rep + 1, setting_text(*t, *c, *d, m), orders[b].join(", "));
        }
        let max_load = number(&max_load_text);
        o += &match check_machine(max_load) {
            Some(busy) => format!("machine check: {busy}\n"),
            None => format!("machine check: quiet (load {}, max {max_load_text})\n", fixed(loadavg()[0], 2)),
        };
        print!("{o}");
        return Ok(());
    }
    if let Some((_, Err(e))) = relevance_checks.iter().find(|(_, r)| r.is_err()) {
        return Err(e.clone());
    }
    if agent == Agent::Codex {
        eprintln!("Codex has no dollar-budget limit; --budget-usd applies only to Claude. Dollar cost will be unknown.");
    }
    let vers = versions(agent, &model, &bin);
    let rev = long.revise.map(|r| format!(", revise {}", js_num(r))).unwrap_or_default();
    let j = |xs: &[f64]| xs.iter().map(|x| js_num(*x)).collect::<Vec<_>>().join(", ");
    let mut meta: Vec<(String, String)> = vec![
        ("date".into(), iso_now()),
        ("agent".into(), agent.as_str().into()),
        ("model".into(), model.clone()),
        (
            "workload".into(),
            if long_workload { format!("{} ({} features × {} modules, {} disruptors{rev})", variant.as_str(), long.features, long.feature_modules, long.disruptors) } else { "default".into() },
        ),
        ("seeds".into(), seeds.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", ")),
        ("skew".into(), js_num(skew)),
        ("test-seconds".into(), j(&test_seconds)),
        ("coverage".into(), j(&coverages)),
        ("order".into(), method.clone()),
        ("repeat".into(), js_num(repeat as f64)),
        ("mascc".into(), vers["mascc"].as_str().unwrap_or("unknown").into()),
        ("mascc bin".into(), format!("{} (sha256 {})", bin.display(), js_slice(vers["masccBin"]["sha256"].as_str().unwrap_or(""), 0, 12))),
        (format!("{} CLI", agent.as_str()), vers["agentCli"].as_str().unwrap_or("unknown").into()),
    ];
    if agent == Agent::Claude {
        meta.push(("allowlist".into(), allowlist_meta()));
    }
    let tasks_meta = match &only {
        Some(o) => format!("{} ({})", o.len(), o.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")),
        None if long_workload => wl.workload.tasks.len().to_string(),
        None => n_tasks.to_string(),
    };
    meta.extend([
        ("tasks".into(), tasks_meta),
        ("agents".into(), agents.clone()),
        ("max-recoveries".into(), v.or("max-recoveries", "2").into()),
        ("budget-usd".into(), if agent == Agent::Codex { "not supported".into() } else { v.or("budget-usd", "0.5").into() }),
        ("reads".into(), v.or("reads", "read-committed").into()),
        ("landing".into(), v.or("landing", "whole").into()),
        ("workspaces".into(), workspaces.clone()),
        ("transcripts".into(), if keep_transcripts { "kept (transcripts/)".into() } else { "not kept".into() }),
    ]);
    let out = v.get("out").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("bench/results/live-{}", iso_now().replace([':', '.'], "-"))));
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let out_abs = mascc_stig_core::home::resolve(&out);
    let mut results: Vec<Value> = Vec::new();
    if delay_given {
        meta.push(("delay (s)".into(), j(&delays)));
    }
    if relevance_given {
        meta.push(("relevance".into(), relevances.iter().flatten().cloned().collect::<Vec<_>>().join(", ")));
    }
    for (block, (rep, seed, ts, coverage, delay, relevance)) in blocks.iter().enumerate() {
        for (i, name) in orders[block].iter().enumerate() {
            let condition = live_condition(name).expect("a live condition");
            if !v.flag("allow-busy") {
                wait_for_quiet(number(&max_load_text), number(v.or("wait-busy-min", "10")) * 60_000.0)?;
            }
            let load_start = loadavg();
            let cfg = LiveConfig {
                agent,
                condition: condition.clone(),
                seed: *seed,
                skew,
                tasks: n_tasks,
                only: only.clone(),
                agents: number(&agents) as usize,
                model: model.clone(),
                budget_usd,
                timeout_ms,
                max_recoveries: number(v.or("max-recoveries", "2")) as i64,
                keep: v.flag("keep"),
                reads: v.or("reads", "read-committed").into(),
                landing: v.or("landing", "whole").into(),
                workspaces: workspaces.clone(),
                test_seconds: *ts,
                coverage: *coverage,
                delay_s: delay_given.then_some(*delay),
                relevance: relevance.clone(),
                long_workload,
                variant,
                long: long.clone(),
                keep_transcripts,
                transcripts: Some((
                    out_abs.join("transcripts"),
                    Some(transcript_prefix(name, *seed, *rep, repeat, (settings.len() > 1).then_some((*ts, *coverage)), (delays.len() > 1).then_some(*delay)) + &relevance.as_ref().filter(|_| relevances.len() > 1).map(|m| format!("-relevance-{m}")).unwrap_or_default()),
                )),
                path_prefix: None,
                trace: v.get("trace").map(|t| mascc_stig_core::home::resolve(Path::new(t))),
                bin: Some(bin.clone()),
                person: None,
            };
            let mut r = live_run(&cfg, &default_runner)?;
            let o = r.as_object_mut().expect("a run");
            o.insert("block".into(), json!(block + 1));
            o.insert("position".into(), json!(i + 1));
            o.insert("loadStart".into(), json!(load_start.iter().map(|x| num(Some(*x))).collect::<Vec<_>>()));
            o.insert("loadEnd".into(), json!(loadavg().iter().map(|x| num(Some(*x))).collect::<Vec<_>>()));
            o.insert("versions".into(), vers.clone());
            results.push(r.clone());
            write_out(&out, "runs.json", &mascc_stig_core::json::pretty(&Value::Array(results.clone())))?;
            write_out(&out, "results.csv", &report::to_csv(&results))?;
            write_out(&out, "report.md", &report::to_markdown(&results, &meta))?;
            eprint!("{}", summary_line(&r, &condition.name, *rep, *seed, i));
        }
    }
    println!("wrote {}/{{runs.json,results.csv,report.md}}", out.display());
    Ok(())
}

fn summary_line(r: &Value, name: &str, rep: usize, seed: i64, i: usize) -> String {
    let m = &r["metrics"];
    let n = |v: &Value, k: &str| js_num(v.get(k).and_then(Value::as_f64).unwrap_or(0.0));
    let cost = |v: Option<f64>| v.map(|c| fixed(c, 3)).unwrap_or_else(|| "unknown".into());
    let makespan = m["makespanMs"].as_f64().map(|x| format!("{} s", fixed(x / 1000.0, 0))).unwrap_or_else(|| "—".into());
    let calls = if r["calls"].is_null() { String::new() } else { format!(", {}/{} calls Bash", n(r, "bashCalls"), n(r, "calls")) };
    let mut s = format!(
        "  {name:<12} rep {} {} seed {seed} pos {}: {}/{} correct, {} broken ({} fixed, {} passed the visible suite), {} conflicts, {} rejected ({}/{} would have passed), {} given up; {} agent runs ({} redos), ${}, makespan {makespan}{calls}; wasted {} runs, {} s, ${}{}\n",
        rep + 1,
        report::settings_of(r),
        i + 1,
        n(r, "correct"),
        n(r, "tasks"),
        n(r, "broken"),
        n(r, "brokenFixed"),
        n(r, "brokenPassedVisible"),
        n(r, "conflicts"),
        n(r, "rejections"),
        n(r, "rejectionsThatWouldHavePassed"),
        n(r, "rejectionsProbed"),
        n(r, "givenUp"),
        n(m, "agentRuns"),
        n(m, "redos"),
        cost(r["costUsd"].as_f64()),
        report::js_string(&m["wastedRuns"]),
        fixed(m["wastedMs"].as_f64().unwrap_or(0.0) / 1000.0, 0),
        cost(m["wastedCostUsd"].as_f64()),
        if m["allCorrect"] == json!(true) { "; all correct" } else { "; NOT all correct" }
    );
    for p in r["pairs"].as_array().into_iter().flatten() {
        let aware = p["aware"]["kind"].as_str().unwrap_or("nothing");
        let w = p["fromWriteMs"].as_f64().map(|x| format!(" {} s after the write", fixed(x / 1000.0, 1))).unwrap_or_default();
        let a = match &p["adapted"] {
            Value::Bool(true) => ", adapted",
            Value::Bool(false) => ", not adapted",
            _ => "",
        };
        s += &format!("    t{} {} {} → t{}: {}, told by {aware}{w}{a}\n", p["disruptor"], report::js_string(&p["change"]), report::js_string(&p["helper"]), p["feature"], report::js_string(&p["order"]));
    }
    s
}

/// Where an agent run's transcript goes (--keep-transcripts): <dir>/<prefix>-t<task>-<attempt>.jsonl; None if not kept.
pub fn transcript_file(cfg: &LiveConfig, task: usize, attempt: i64) -> Option<PathBuf> {
    if !cfg.keep_transcripts {
        return None;
    }
    let (dir, prefix) = cfg.transcripts.as_ref()?;
    let prefix = prefix.clone().unwrap_or_else(|| format!("{}-seed{}", cfg.condition.name, cfg.seed));
    Some(dir.join(format!("{prefix}-t{task}-{attempt}.jsonl")))
}

/// The CLI's transcript prefix: <condition>-seed<k>, and the repetition and workload setting when there are several.
pub fn transcript_prefix(condition: &str, seed: i64, rep: usize, repeat: usize, setting: Option<(f64, f64)>, delay: Option<f64>) -> String {
    format!(
        "{condition}-seed{seed}{}{}{}",
        if repeat > 1 { format!("-rep{}", rep + 1) } else { String::new() },
        setting.map(|(t, c)| format!("-tests{}-cov{}", js_num(t), js_num(c))).unwrap_or_default(),
        delay.map(|d| format!("-delay{}", js_num(d))).unwrap_or_default()
    )
}

/// `--delay` seconds as mascc's MASCC_TEST_NEWS_DELAY_MS.
pub fn delay_ms(delay_s: f64) -> i64 {
    (delay_s * 1000.0).round() as i64
}

/// The environment `--delay` gives a run's agents (and so their hooks): the news delay, when positive.
pub fn delay_env(delay_s: Option<f64>) -> Vec<(String, String)> {
    match delay_s {
        Some(d) if d > 0.0 => vec![("MASCC_TEST_NEWS_DELAY_MS".to_string(), delay_ms(d).to_string())],
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------- one run

/// report.md's allowlist line: its version, so results of different versions are not compared as one condition.
pub fn allowlist_meta() -> String {
    format!("version {ALLOWLIST_VERSION} (Claude's --allowedTools; runs.json `allowlistVersion`; results without it ran with version 1, see bench/README.md)")
}

#[derive(Debug, Clone)]
pub struct LiveConfig {
    pub agent: Agent,
    pub condition: Condition,
    pub seed: i64,
    pub skew: f64,
    pub tasks: usize,
    pub only: Option<Vec<usize>>,
    pub agents: usize,
    pub model: String,
    pub budget_usd: f64,
    pub timeout_ms: u64,
    pub max_recoveries: i64,
    pub keep: bool,
    /// Policy landing.reads and landing.scope.
    pub reads: String,
    pub landing: String,
    /// The agents' workspaces: git worktrees made with plain `git worktree add` ("git"), or with `mascc worktree new`
    /// ("mascc"); clones of the run's shared remote made with `mascc workspace new --kind clone` ("clone"); or clones
    /// and mascc's worktrees in turn, a clone first ("mixed").
    pub workspaces: String,
    pub test_seconds: f64,
    pub coverage: f64,
    /// `--delay`: hold back what agents learn about each other by this many seconds (None: not given).
    pub delay_s: Option<f64>,
    /// `--relevance`: the policy's warn.relevance (None: not given, mascc's default).
    pub relevance: Option<String>,
    /// --workload long, text or mixed (`variant`), and its sizes.
    pub long_workload: bool,
    pub variant: Variant,
    pub long: LongParams,
    /// Keep each agent run's transcript in `transcripts` (dir, prefix: <condition>-seed<k> by default).
    pub keep_transcripts: bool,
    pub transcripts: Option<(PathBuf, Option<String>)>,
    /// Put first on the agents' PATH (set by the harness for warn+uncommitted: a `mascc` that runs the build).
    pub path_prefix: Option<PathBuf>,
    /// Record a golden trace into this directory.
    pub trace: Option<PathBuf>,
    /// The mascc executable (default: this checkout's target/release/mascc).
    pub bin: Option<PathBuf>,
    /// `--workload branches`: the run is one person's inner level, on a clone of the shared remote and its own
    /// feature branch (crate::branches).
    pub person: Option<crate::branches::PersonSetup>,
}

impl LiveConfig {
    /// A configuration with live.ts's defaults for this condition (seed 1, the default workload).
    pub fn new(condition: Condition) -> LiveConfig {
        LiveConfig {
            agent: Agent::Claude,
            condition,
            seed: 1,
            skew: 0.8,
            tasks: 12,
            only: None,
            agents: 3,
            model: "haiku".into(),
            budget_usd: 0.5,
            timeout_ms: 600_000,
            max_recoveries: 2,
            keep: false,
            reads: "read-committed".into(),
            landing: "whole".into(),
            workspaces: "git".into(),
            test_seconds: 0.0,
            coverage: 1.0,
            delay_s: None,
            relevance: None,
            long_workload: false,
            variant: Variant::Long,
            long: DEFAULT_LONG,
            keep_transcripts: false,
            transcripts: None,
            path_prefix: None,
            trace: None,
            bin: None,
            person: None,
        }
    }
}

/// What an agent runner gets for one agent run.
pub struct AgentCall<'a> {
    pub cfg: &'a LiveConfig,
    /// MASCC_HOME of the run.
    pub home: &'a Path,
    /// mascc's hooks.json, or None for the controls.
    pub settings: Option<&'a Path>,
    pub wt: &'a Path,
    pub task: &'a Task,
    pub attempt: i64,
    pub kind: RunKind,
    pub text: &'a str,
    pub transcript: Option<&'a Path>,
    /// `--workspaces sandbox`: the environment of the agent's sandbox (its state directory, the remote helper on its
    /// PATH), on top of the run's. Empty otherwise.
    pub env: &'a [(String, String)],
}

/// Runs one agent on a task in a workspace (the real CLIs: default_runner; tests: scripted agents).
pub type AgentRunner<'a> = dyn Fn(&AgentCall) -> AgentRun + Sync + 'a;

/// The real agent: `claude -p` or `codex exec` (live_agent::run_agent).
pub fn default_runner(c: &AgentCall) -> AgentRun {
    let cfg = c.cfg;
    let mut extra: Vec<String> = Vec::new();
    if cfg.long_workload {
        extra.extend(LONG_TOOLS.iter().map(|s| s.to_string()));
    }
    if cfg.condition.uncommitted {
        extra.extend(PEEK_TOOLS.iter().map(|s| s.to_string()));
    }
    if cfg.person.is_some() {
        extra.extend(crate::branches::PERSON_TOOLS.iter().map(|s| s.to_string()));
    }
    let ac = AgentConfig {
        agent: cfg.agent,
        model: cfg.model.clone(),
        budget_usd: cfg.budget_usd,
        timeout_ms: cfg.timeout_ms,
        extra_tools: extra,
        keep_transcripts: cfg.keep_transcripts,
        path_prefix: cfg.path_prefix.clone(),
        env: {
            let mut env = if cfg.agent == Agent::Claude { bash_timeout_env(cfg.test_seconds) } else { Vec::new() };
            env.extend(delay_env(cfg.delay_s));
            env
        },
    };
    let settings = c.settings.map(|s| s.to_string_lossy().into_owned());
    run_agent(&ac, &AgentJob { home: c.home, settings: settings.as_deref(), wt: c.wt, task: c.task.id as i64, attempt: c.attempt, kind: c.kind, text: c.text, transcript: c.transcript, env: c.env })
}

#[derive(Debug, Clone)]
struct Job {
    task: Task,
    attempt: i64,
    /// The attempt line: the attempt number of the fresh workspace (a repair keeps its job's line). See waste.rs.
    line: i64,
    kind: RunKind,
    text: String,
    branch: String,
    wt: PathBuf,
    /// Its workspace is a clone: its refs and objects are its own, not the main checkout's (see [`pin`]).
    clone: bool,
}

#[derive(Debug, Clone)]
struct Note {
    task: i64,
    line: i64,
    at_ms: f64,
    kind: String,
    severity: String,
    path: Option<String>,
    message: String,
    hook_ms: Option<f64>,
    timed_out: Option<bool>,
    in_context: Option<bool>,
    /// What the hook printed for it (its sentence, envelope and hunks): characters and tokens, as mascc recorded them
    /// at delivery (None: a mascc before 2026-11-26).
    delivered: Option<(f64, f64)>,
    /// For the first warning of a delivery, the whole text the hook printed (its header and every line).
    delivery: Option<(f64, f64)>,
    /// How it matched the work (`precision`: lines, file, names, symbol; None: a warning about the work's own sync,
    /// checkpoint or landing).
    matched: Option<String>,
}

impl Note {
    fn to_json(&self) -> Value {
        let pair = |p: Option<(f64, f64)>, i: usize| num(p.map(|x| if i == 0 { x.0 } else { x.1 }));
        json!({"task": self.task, "line": self.line, "atMs": num(Some(self.at_ms)), "kind": self.kind, "severity": self.severity, "path": self.path,
               "message": self.message, "hookMs": num(self.hook_ms), "timedOut": self.timed_out, "inContext": self.in_context,
               "deliveredChars": pair(self.delivered, 0), "deliveredTokens": pair(self.delivered, 1),
               "deliveryChars": pair(self.delivery, 0), "deliveryTokens": pair(self.delivery, 1), "matched": self.matched})
    }
}

/// What a run records while it runs (live.ts's `res`, and the timeline of the long workload).
#[derive(Default)]
struct State {
    /// Workspaces made so far (`--workspaces mixed` alternates by it).
    made: u64,
    queue: VecDeque<Job>,
    /// workspace → its task and attempt line.
    owner: HashMap<String, (i64, i64)>,
    t0: Option<f64>,
    correct: u64,
    broken: u64,
    broken_passed_visible: u64,
    rejections: u64,
    conflicts: u64,
    given_up: u64,
    partials: u64,
    agent_failures: u64,
    broken_fixed: u64,
    agent_runs: Vec<AgentRun>,
    cost_usd: Option<f64>,
    rejection_details: Vec<Value>,
    /// (task, attempt): main and the tip are pinned under refs/probes/<n>/.
    probes: Vec<(i64, i64)>,
    agent_starts: Vec<Value>,
    landings: Vec<(i64, i64, f64, i64)>,
    integrations: Vec<(i64, i64, i64, &'static str, f64)>,
    log: Vec<String>,
    waits: Vec<Map<String, Value>>,
    waited_from: HashMap<String, (f64, String)>,
    broke_once: HashSet<usize>,
    writes: HashMap<usize, f64>,
    disruptor_landed: HashMap<usize, (f64, Vec<String>)>,
    first_integration: HashMap<usize, f64>,
}

impl State {
    fn since(&self) -> f64 {
        now_ms() - self.t0.unwrap_or_else(now_ms)
    }
}

/// Sets process environment variables for the run's git hooks (they inherit the harness's environment), restoring
/// them when dropped.
struct EnvGuard(Vec<(String, Option<String>)>);

impl EnvGuard {
    fn set(&mut self, k: &str, v: &str) {
        self.0.push((k.into(), std::env::var(k).ok()));
        std::env::set_var(k, v);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..).rev() {
            match v {
                Some(v) => std::env::set_var(&k, v),
                None => std::env::remove_var(&k),
            }
        }
    }
}

enum Turn {
    Done,
    Deferred,
}

struct Live<'a> {
    cfg: &'a LiveConfig,
    run: &'a Run,
    workspaces: String,
    with_mascc: bool,
    gated: bool,
    merge_queue: bool,
    state: Mutex<State>,
    integrating: Mutex<()>,
}

fn queue_merge(run: &Run, branch: &str) -> (&'static str, String) {
    let dir = run.root.join(format!("ci-{branch}-{}", now_ms() as u64));
    let d = dir.to_string_lossy().into_owned();
    git(&run.main, &["worktree", "add", "-q", "--detach", &d, &run.target]);
    let out = (|| {
        if !git_ok(&dir, &["merge", "-q", "--no-ff", "--no-edit", branch]) {
            return ("conflict", String::new());
        }
        let o = Command::new("python3").arg("run_tests.py").current_dir(&dir).env("PYTHONDONTWRITEBYTECODE", "1").output();
        let (ok, text) = match o {
            Ok(o) => (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))),
            Err(e) => (false, e.to_string()),
        };
        if !ok {
            let lines: Vec<&str> = text.trim().split('\n').collect();
            return ("rejected", lines[lines.len().saturating_sub(20)..].join("\n"));
        }
        let head = git(&dir, &["rev-parse", "HEAD"]);
        git(&run.main, &["merge", "-q", "--ff-only", &head]);
        ("landed", String::new())
    })();
    git_ok(&run.main, &["worktree", "remove", "--force", &d]);
    out
}

/// `git` in `cwd`, its stdout trimmed; None if it fails (where [`git`] would panic).
fn git_maybe(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(cwd).stdin(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Pin the HEAD of the agent's workspace `wt` as `refname` in the main checkout, where the probes read it after the run.
/// A worktree shares the main checkout's refs and objects; a clone has its own, so its HEAD is fetched from it. The
/// workspace may be gone by the time the probes run, so the pin is made now. false: it could not be made (the probe
/// that needs it is then recorded as unknown).
fn pin(run: &Run, wt: &Path, refname: &str) -> bool {
    let Some(head) = git_maybe(wt, &["rev-parse", "--verify", "HEAD^{commit}"]) else { return false };
    if git_ok(&run.main, &["cat-file", "-e", &format!("{head}^{{commit}}")]) {
        return git_ok(&run.main, &["update-ref", refname, &head]);
    }
    git_ok(&run.main, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", &wt.to_string_lossy(), &format!("+{head}:{refname}")])
        || git_ok(&run.main, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", &wt.to_string_lossy(), &format!("+HEAD:{refname}")])
}

/// The commit a probe ref names in the main checkout (None: it was never pinned).
fn pinned(run: &Run, refname: &str) -> Option<String> {
    git_maybe(&run.main, &["rev-parse", "-q", "--verify", &format!("{refname}^{{commit}}")])
}

/// Before a plain-git integration in the main checkout (no gate, or the merge queue): a clone's branch is its own, so
/// the clone publishes its state (as its hook does after the agent's commit) and the main checkout takes the branch in
/// from it. A worktree's branch is already there.
fn take_branch_in(run: &Run, job: &Job) {
    if !job.clone {
        return;
    }
    if let Some(remote) = run.sandbox_remote() {
        // A sandbox's branch reaches the main checkout only through the gateway: pushed to the shared remote, fetched
        // from there. Published first, as for a clone: the coordinator's `refs/heads/<branch>` is its mirror of the
        // clone's published branch, which any reader of the published state sets back to the last published HEAD
        // (mascc-stig-git clone::wip `mirror_branch`): a publish from before the commit (the agent's last hook) would undo
        // the fetch, and the merge take the branch's base, so the landing lands nothing (seen at load 150 to 250).
        run.cli(&["workspace", "publish"], &job.wt);
        let head = git(&job.wt, &["rev-parse", "HEAD"]);
        let until = Instant::now() + Duration::from_secs(120);
        loop {
            git_ok(&job.wt, &["push", "-q", "--no-verify", "origin", &format!("+HEAD:refs/heads/{}", job.branch)]);
            git_ok(&run.main, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", &remote, &format!("+refs/heads/{0}:refs/heads/{0}", job.branch)]);
            if git_maybe(&run.main, &["rev-parse", "-q", "--verify", &format!("refs/heads/{}", job.branch)]).as_deref() == Some(head.as_str()) || Instant::now() >= until {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    run.cli(&["workspace", "publish"], &job.wt);
    let spec = format!("+refs/heads/{0}:refs/heads/{0}", job.branch);
    git_ok(&run.main, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", &job.wt.to_string_lossy(), &spec]);
}

/// When the landing of `txn` moved the target (epoch ms), as the coordinator's store recorded it: the landing's
/// commit record, written as the target ref moved.
fn target_moved_at(run: &Run, txn: i64) -> Option<f64> {
    let db = Store::open(&run.state_dir()).ok()?;
    db.db
        .query_row("SELECT finished_at FROM commit_rec WHERE txn_id = ? AND result IN ('landed', 'partial') ORDER BY id DESC LIMIT 1", [txn], |r| r.get::<_, f64>(0))
        .ok()
}

/// When `branch` of the checkout `dir` last moved (epoch ms): its loose ref file's modification time, if the file holds
/// the branch's commit (a packed ref has no time of its own).
fn ref_moved_at(dir: &Path, branch: &str) -> Option<f64> {
    let rel = git(dir, &["rev-parse", "--git-path", &format!("refs/heads/{branch}")]);
    let path = dir.join(rel);
    if fs::read_to_string(&path).ok()?.trim() != git(dir, &["rev-parse", branch]) {
        return None;
    }
    let at = fs::metadata(&path).ok()?.modified().ok()?;
    Some(at.duration_since(UNIX_EPOCH).ok()?.as_secs_f64() * 1000.0)
}

/// Remove the agent's workspace: `mascc workspace remove` for a clone, `git worktree remove` for a worktree.
fn remove_workspace(run: &Run, job: &Job) {
    let wts = job.wt.to_string_lossy().into_owned();
    if run.sandbox_env_at(&job.wt).is_some() {
        // The coordinator forgets the sandbox's workspace (by its id, from the clone's config); its files are deleted.
        let id = git_maybe(&job.wt, &["config", "mascc.workspace"]).unwrap_or_default();
        run.cli(&["workspace", "remove", &id], &run.main);
        run.forget_sandbox(&job.wt);
        let _ = fs::remove_dir_all(&job.wt);
    } else if job.clone {
        run.cli(&["workspace", "remove", &wts], &run.main);
    } else {
        git_ok(&run.main, &["worktree", "remove", "--force", &wts]);
    }
}

/// Would the branch tip, merged onto main as it was, have passed the oracle? (None: it doesn't merge cleanly) Run after
/// the run. `also`: a further check on the merged result (the long workload's goal check).
fn probe(run: &Run, main: &str, tip: &str, also: &dyn Fn(&Path) -> bool) -> Option<bool> {
    let dir = run.root.join(format!("probe-{}-{}", js_slice(tip, 0, 12), now_ms() as u64));
    let d = dir.to_string_lossy().into_owned();
    git(&run.main, &["worktree", "add", "-q", "--detach", &d, main]);
    let r = if git_ok(&dir, &["-c", "user.name=probe", "-c", "user.email=probe@example.com", "merge", "-q", "--no-edit", tip]) {
        Some(run.oracle(Some(&dir)).0 && also(&dir))
    } else {
        None
    };
    git_ok(&run.main, &["worktree", "remove", "--force", &d]);
    r
}

/// The goal check on a commit of main, in a detached workspace. Run after the run.
fn goals_at(run: &Run, commit: &str) -> Map<String, Value> {
    let dir = run.root.join(format!("goals-{}-{}", js_slice(commit, 0, 12), now_ms() as u64));
    let d = dir.to_string_lossy().into_owned();
    git(&run.main, &["worktree", "add", "-q", "--detach", &d, commit]);
    let goals = goals_on(run, &dir);
    git_ok(&run.main, &["worktree", "remove", "--force", &d]);
    goals
}

/// The tasks whose goal is missing from main at the end, checked where their own landing left main (`at_landing`;
/// None: the task never landed). true: the goal held when it landed, so a later landing removed it (a lost update);
/// false: it was missing already, so the task's work was incomplete when it landed (an agent's miss, not mascc's).
/// With one log line per landed task.
fn goals_at_landing(ids: &[usize], goals: &Map<String, Value>, at_landing: &dyn Fn(usize) -> Option<bool>) -> (Map<String, Value>, Vec<String>) {
    let (mut out, mut log) = (Map::new(), Vec::new());
    for &id in ids {
        if goals.get(&id.to_string()) == Some(&json!(true)) {
            continue;
        }
        let Some(held) = at_landing(id) else { continue };
        out.insert(id.to_string(), json!(held));
        log.push(if held {
            format!("goal t{id}: on main when t{id} landed, missing at the end: a later landing removed it (lost update)")
        } else {
            format!("goal t{id}: missing already where t{id}'s own landing left main: its work was incomplete when it landed (not a lost update)")
        });
    }
    (out, log)
}

fn goals_on(run: &Run, dir: &Path) -> Map<String, Value> {
    Command::new("python3")
        .arg(run.harness_dir.join("goals.py"))
        .arg(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

impl Live<'_> {
    fn mascc(&self, args: &[&str], cwd: &Path) {
        if self.with_mascc {
            self.run.cli(args, cwd);
        }
    }

    fn fresh(&self, task: &Task, attempt: i64, text: Option<String>) -> Result<Job, String> {
        let name = format!("t{}{}", task.id, if attempt != 0 { format!("r{attempt}") } else { String::new() });
        let text = text.unwrap_or_else(|| prompt(task));
        let kind = if attempt != 0 { RunKind::Redo } else { RunKind::Initial };
        let wt_dir = self.run.root.join(format!("wt-{name}"));
        if self.workspaces == "sandbox" {
            let n = {
                let mut st = self.state.lock().expect("state");
                st.made += 1;
                st.made - 1
            };
            self.run.new_sandbox(n as usize, &name, &wt_dir)?;
            let wt = fs::canonicalize(&wt_dir).map_err(|e| format!("{}: {e}", wt_dir.display()))?;
            let job = Job { task: task.clone(), attempt, line: attempt, kind, text, branch: name, wt, clone: true };
            self.state.lock().expect("state").owner.insert(job.wt.to_string_lossy().into_owned(), (task.id as i64, attempt));
            return Ok(job);
        }
        let clone = match self.workspaces.as_str() {
            "clone" => true,
            "mixed" => {
                let mut st = self.state.lock().expect("state");
                st.made += 1;
                st.made % 2 == 1
            }
            _ => false,
        };
        let job = if clone {
            let d = wt_dir.to_string_lossy().into_owned();
            let r = self.run.cli(&["workspace", "new", "--kind", "clone", &name, "--target", &self.run.target, "--dir", &d, "--json"], &self.run.main);
            if r.code != 0 {
                return Err(format!("mascc workspace new --kind clone: {}", r.stderr));
            }
            let w: Value = serde_json::from_str(&r.stdout).map_err(|e| format!("mascc workspace new --json: {e}"))?;
            Job { task: task.clone(), attempt, line: attempt, kind, text, branch: report::s(&w, "branch").into(), wt: PathBuf::from(report::s(&w, "path")), clone: true }
        } else if self.workspaces == "mascc" || self.workspaces == "mixed" {
            // Workspace ownership: mascc creates the workspace (branch mascc/<name>) and records it.
            let d = wt_dir.to_string_lossy().into_owned();
            let r = self.run.cli(&["worktree", "new", &name, "--target", &self.run.target, "--dir", &d, "--json"], &self.run.main);
            if r.code != 0 {
                return Err(format!("mascc worktree new: {}", r.stderr));
            }
            let w: Value = serde_json::from_str(&r.stdout).map_err(|e| format!("mascc worktree new --json: {e}"))?;
            Job { task: task.clone(), attempt, line: attempt, kind, text, branch: report::s(&w, "branch").into(), wt: PathBuf::from(report::s(&w, "path")), clone: false }
        } else {
            git(&self.run.main, &["worktree", "add", "-q", "-b", &name, &wt_dir.to_string_lossy(), &self.run.target]);
            Job { task: task.clone(), attempt, line: attempt, kind, text, branch: name, wt: wt_dir, clone: false }
        };
        self.state.lock().expect("state").owner.insert(job.wt.to_string_lossy().into_owned(), (task.id as i64, attempt));
        Ok(job)
    }

    fn event(&self, st: &mut State, job: &Job, outcome: &'static str) {
        let at = st.since();
        st.integrations.push((job.task.id as i64, job.attempt, job.line, outcome, at));
    }

    fn label(job: &Job) -> String {
        format!("{} ({} {})", job.branch, job.task.kind.as_str(), job.task.target)
    }

    /// One integration (the caller holds the integration lock).
    fn integrate_now(&self, job: &Job) -> Result<Turn, String> {
        let (run, cfg) = (self.run, self.cfg);
        let wt = &job.wt;
        let wts = wt.to_string_lossy().into_owned();
        git(wt, &["add", "-A"]);
        if !git(wt, &["status", "--porcelain"]).is_empty() {
            git(wt, &["commit", "-q", "-m", &format!("task {}: {} {}", job.task.id, job.task.kind.as_str(), job.task.target)]);
        }
        let target = run.target.clone();
        if git(wt, &["rev-list", "--count", &format!("{target}..HEAD")]) == "0" {
            let mut st = self.state.lock().expect("state");
            st.log.push(format!("{}: no change", job.branch));
            self.event(&mut st, job, "no change");
            drop(st);
            remove_workspace(run, job);
            return Ok(Turn::Done);
        }
        {
            let mut st = self.state.lock().expect("state");
            if !st.first_integration.contains_key(&job.task.id) {
                let at = st.since();
                st.first_integration.insert(job.task.id, at);
                drop(st);
                pin(run, wt, &format!("refs/probes/first/{}", job.task.id));
            }
        }
        let main_before = git(&run.main, &["rev-parse", &target]);
        let outcome: &'static str;
        let mut reason = String::new();
        let mut failure = Failure::default();
        let mut messages: Vec<String> = Vec::new();
        // When the landing moved the target (epoch ms), and other agents could see main moved (and act on it). A gated
        // landing: as its store recorded it; `mascc land` exits later, after the work states it queued. A plain merge:
        // as the ref was written; `git merge` exits later, after its post-merge hook (mascc's, which records the merge
        // and queues its warnings: seconds under load).
        let mut moved_at: Option<f64> = None;
        if self.gated {
            let peek_wait = cfg.condition.uncommitted;
            let mut args = vec!["land", "--json", "--target", &target];
            if !peek_wait {
                args.extend(["--wait", "--poll", "1000"]);
            }
            let r = run.cli(&args, wt);
            let out: Option<Value> = if r.stdout.is_empty() {
                None
            } else {
                let v: Value = serde_json::from_str(&r.stdout).map_err(|e| format!("mascc land --json: {e}: {}", r.stdout))?;
                v.get("results").and_then(|x| x.get(0)).cloned()
            };
            let result = out.as_ref().map(|o| report::s(o, "result").to_string()).unwrap_or_default();
            let out_reason = out.as_ref().and_then(|o| o.get("reason")).and_then(Value::as_str).map(str::to_string);
            if peek_wait && result == "deferred" {
                let mut st = self.state.lock().expect("state");
                if !st.waited_from.contains_key(&wts) {
                    let at = st.since();
                    st.waited_from.insert(wts.clone(), (at, out_reason.clone().unwrap_or_default()));
                    st.log.push(format!("{}: waiting to land — {}", Self::label(job), out_reason.clone().map_or("null".into(), |x| x)));
                }
                return Ok(Turn::Deferred);
            }
            outcome = if result == "landed" {
                "landed"
            } else if out_reason.as_deref().is_some_and(|x| x.starts_with("textual conflict")) {
                "conflict"
            } else {
                "rejected"
            };
            if result == "partial" {
                self.state.lock().expect("state").partials += 1;
            }
            if outcome == "landed" {
                moved_at = out.as_ref().and_then(|o| o.get("txnId")).and_then(Value::as_i64).and_then(|t| target_moved_at(run, t));
            }
            reason = out_reason.unwrap_or_else(|| r.stderr.trim().to_string());
            if outcome != "landed" {
                failure = failure_from(out.as_ref());
                let blocking: Vec<Value> = out.as_ref().map(|o| report::arr(o, "blocking").to_vec()).unwrap_or_default();
                messages = blocking.iter().map(|f| report::s(f, "message").to_string()).collect();
                if !blocking.is_empty() {
                    let parts: Vec<String> = blocking
                        .iter()
                        .map(|f| {
                            let syms: Vec<&str> = report::arr(f, "symbols").iter().filter_map(Value::as_str).collect();
                            format!(
                                "{}{}{}",
                                report::s(f, "kind"),
                                if syms.is_empty() { String::new() } else { format!(" {}", syms.join(",")) },
                                f.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(|p| format!(" {p}")).unwrap_or_default()
                            )
                        })
                        .collect();
                    reason += &format!(" [{}]", parts.join("; "));
                }
                let findings: Vec<Value> = blocking
                    .iter()
                    .map(|f| {
                        let mut m = Map::new();
                        m.insert("kind".into(), f.get("kind").cloned().unwrap_or(Value::Null));
                        if let Some(d) = f.get("direction").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                            m.insert("direction".into(), json!(d));
                        }
                        m.insert("path".into(), f.get("path").cloned().unwrap_or(Value::Null));
                        m.insert("message".into(), f.get("message").cloned().unwrap_or(Value::Null));
                        Value::Object(m)
                    })
                    .collect();
                self.state.lock().expect("state").rejection_details.push(json!({"task": job.task.id, "attempt": job.attempt, "findings": findings}));
            }
        } else if self.merge_queue {
            take_branch_in(run, job);
            let (o, output) = queue_merge(run, &job.branch);
            outcome = o;
            reason = match o {
                "conflict" => "git merge conflict".into(),
                "rejected" => "the tests failed on the merged result".into(),
                _ => String::new(),
            };
            // The repair turn gets the test output, where the gated conditions give mascc's findings.
            if o == "rejected" {
                messages = output.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect();
                self.state.lock().expect("state").rejection_details.push(json!({"task": job.task.id, "attempt": job.attempt, "findings": [{"kind": "tests", "path": null, "message": output}]}));
            }
        } else {
            take_branch_in(run, job);
            outcome = if git_ok(&run.main, &["merge", "-q", "--no-ff", "--no-edit", &job.branch]) { "landed" } else { "conflict" };
            if outcome == "conflict" {
                git_ok(&run.main, &["merge", "--abort"]);
                reason = "git merge conflict".into();
            } else {
                moved_at = ref_moved_at(&run.main, &target);
                if let Some(remote) = run.sandbox_remote() {
                    // The sandboxes see main only on the shared remote: the merge job pushes it there.
                    git_ok(&run.main, &["push", "-q", "--no-verify", &remote, "refs/heads/main:refs/heads/main"]);
                }
            }
        }
        {
            let mut st = self.state.lock().expect("state");
            if let Some((at, why)) = st.waited_from.remove(&wts) {
                let ms = st.since() - at;
                let mut w = Map::new();
                w.insert("task".into(), json!(job.task.id));
                w.insert("attempt".into(), json!(job.attempt));
                w.insert("ms".into(), num(Some(ms)));
                w.insert("outcome".into(), json!(outcome));
                w.insert("reason".into(), json!(why));
                if let Some(s) = wait_source(&why) {
                    w.insert("source".into(), json!(s));
                }
                st.waits.push(w);
            }
        }
        if outcome == "landed" {
            // Main has moved: that is the landing's time. The ground truth after it (the oracle) is a measurement.
            let landed_at = {
                let st = self.state.lock().expect("state");
                match (moved_at, st.t0) {
                    (Some(at), Some(t0)) => (at - t0).min(st.since()),
                    _ => st.since(),
                }
            };
            // Main as this task's landing left it: where its goal is checked if it is missing from main at the end.
            git(&run.main, &["update-ref", &format!("refs/probes/landed/{}", job.task.id), &target]);
            let (ok, output) = run.oracle(None);
            remove_workspace(run, job);
            if ok {
                let mut st = self.state.lock().expect("state");
                st.correct += 1;
                st.landings.push((job.task.id as i64, job.attempt, landed_at, job.line));
                st.integrations.push((job.task.id as i64, job.attempt, job.line, "landed", landed_at));
                let id = job.task.id;
                let first_disruptor = job.task.kind == TaskKind::Disruptor && !st.disruptor_landed.contains_key(&id);
                drop(st);
                if job.task.kind == TaskKind::Feature && !git_ok(&run.main, &["rev-parse", "-q", "--verify", &format!("refs/probes/featured/{id}")]) {
                    git(&run.main, &["update-ref", &format!("refs/probes/featured/{id}"), &target]);
                }
                if first_disruptor {
                    let paths: Vec<String> = git(&run.main, &["diff", "--name-only", &main_before, &target]).split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect();
                    self.state.lock().expect("state").disruptor_landed.insert(id, (landed_at, paths));
                    git(&run.main, &["update-ref", &format!("refs/probes/disrupted/{id}"), &target]);
                }
                let mut st = self.state.lock().expect("state");
                if st.broke_once.contains(&id) {
                    st.broken_fixed += 1;
                }
                st.log.push(format!("{}: landed", Self::label(job)));
                return Ok(Turn::Done);
            }
            // It broke main. A team finds that in post-merge CI: revert it, and redo the task with what failed.
            let visible_passed = run.visible(None).0;
            run.revert_main(&main_before);
            let mut st = self.state.lock().expect("state");
            st.broken += 1;
            st.broke_once.insert(job.task.id);
            if visible_passed {
                st.broken_passed_visible += 1;
            }
            self.event(&mut st, job, "broken");
            let give_up = job.attempt >= cfg.max_recoveries;
            st.log.push(format!(
                "{}: landed BROKEN{}, reverted{}",
                Self::label(job),
                if visible_passed { " (the visible suite passed)" } else { "" },
                if give_up { "; given up" } else { "; redo" }
            ));
            if give_up {
                st.given_up += 1;
                return Ok(Turn::Done);
            }
            drop(st);
            let redo = self.fresh(&job.task, job.attempt + 1, Some(broke_prompt(&job.task, &output, visible_passed)))?;
            self.state.lock().expect("state").queue.push_front(redo);
            return Ok(Turn::Done);
        }
        {
            let mut st = self.state.lock().expect("state");
            self.event(&mut st, job, if outcome == "conflict" { "conflict" } else if self.merge_queue { "queue" } else { "rejected" });
            if outcome == "conflict" {
                st.conflicts += 1;
            } else {
                st.rejections += 1;
                // The probe is a measurement, so it runs after the run, off the clock. Pin main and the branch tip now.
                let n = st.probes.len();
                st.probes.push((job.task.id as i64, job.attempt));
                drop(st);
                git(&run.main, &["update-ref", &format!("refs/probes/{n}/main"), &target]);
                pin(run, wt, &format!("refs/probes/{n}/tip"));
                st = self.state.lock().expect("state");
            }
            st.log.push(format!("{}: {outcome} — {reason}", Self::label(job)));
            if job.attempt >= cfg.max_recoveries {
                st.given_up += 1;
                drop(st);
                self.mascc(&["abort", "--release", "--reason", "given up"], wt);
                remove_workspace(run, job);
                return Ok(Turn::Done);
            }
        }
        // Recover: rebase onto main (keeping both sides of add/add conflicts) and repair in place; if that can't be
        // applied, redo from a fresh workspace.
        let rebased = git_ok(wt, &["-c", "merge.conflictStyle=diff3", "rebase", "-q", &target]) || {
            let conflicted: Vec<String> = git(wt, &["diff", "--name-only", "--diff-filter=U"]).split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect();
            let mut ok = true;
            for rel in &conflicted {
                let file = wt.join(rel);
                match resolve_add_add(&fs::read_to_string(&file).unwrap_or_default()) {
                    Some(merged) => {
                        let _ = fs::write(&file, merged);
                    }
                    None => {
                        git_ok(wt, &["rebase", "--abort"]);
                        ok = false;
                        break;
                    }
                }
            }
            ok && {
                git(wt, &["add", "-A"]);
                git_ok(wt, &["-c", "core.editor=true", "rebase", "--continue"])
            }
        };
        if rebased {
            let findings: Vec<String> = if messages.is_empty() { failure.symbols.iter().map(|s| format!("check uses of {s}")).collect() } else { messages };
            let source = (self.merge_queue && outcome == "rejected").then_some("The merge queue's test run");
            let repair = Job { attempt: job.attempt + 1, kind: RunKind::Repair, text: repair_prompt(&job.task, &reason, &findings, source), ..job.clone() };
            self.state.lock().expect("state").queue.push_front(repair);
        } else {
            self.mascc(&["abort", "--reason", "redo"], wt);
            remove_workspace(run, job);
            let redo = self.fresh(&job.task, job.attempt + 1, None)?;
            self.state.lock().expect("state").queue.push_front(redo);
        }
        Ok(Turn::Done)
    }

    /// One agent run and its integration (on its own thread).
    fn agent_job(&self, j: Job, runner: &AgentRunner, home: &Path, settings: Option<&Path>, original: Option<String>) -> Result<(), String> {
        let (run, cfg) = (self.run, self.cfg);
        let started = { self.state.lock().expect("state").t0.unwrap_or_else(now_ms) };
        let start_ms = now_ms() - started;
        // A disruptor's first write of its helper: watched in its workspace (the same in every condition).
        let helper = (j.task.kind == TaskKind::Disruptor).then(|| j.wt.join(crate::text::watched_file(&j.task)));
        let done = std::sync::atomic::AtomicBool::new(false);
        let look = || {
            if let (Some(h), Some(orig)) = (&helper, &original) {
                let mut st = self.state.lock().expect("state");
                if !st.writes.contains_key(&j.task.id) {
                    if let Ok(text) = fs::read_to_string(h) {
                        if &text != orig {
                            // When it was written: the file's mtime (the 100 ms poll alone can be later than a warning
                            // the write caused), never after now.
                            let now = st.since();
                            let mtime = fs::metadata(h).and_then(|m| m.modified()).ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as f64);
                            let at = mtime.map(|m| (m - st.t0.unwrap_or(m)).max(0.0).min(now)).unwrap_or(now);
                            st.writes.insert(j.task.id, at);
                        }
                    }
                }
            }
        };
        let transcript = transcript_file(cfg, j.task.id, j.attempt);
        // In a sandbox: its own state directory and the remote helper; the agent keeps the run's HOME (its login).
        let sandbox_env: Vec<(String, String)> = run.sandbox_env_at(&j.wt).unwrap_or_default().into_iter().filter(|(k, _)| k != "HOME").collect();
        let ar = std::thread::scope(|s| {
            if helper.is_some() {
                s.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        look();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                });
            }
            let text = crate::branches::for_target(&j.text, &run.target);
            let ar = runner(&AgentCall {
                cfg,
                home,
                settings,
                wt: &j.wt,
                task: &j.task,
                attempt: j.attempt,
                kind: j.kind,
                text: &text,
                transcript: transcript.as_deref(),
                env: &sandbox_env,
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            ar
        });
        look();
        let mut ar = ar;
        ar.line = Some(j.line);
        ar.at_ms = Some(start_ms);
        if let (Some(t), Some((dir, _))) = (&transcript, &cfg.transcripts) {
            if t.exists() {
                let base = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                ar.transcript = Some(format!("{base}/{}", t.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
            }
        }
        let failed = ar.error.is_some() || ar.timed_out;
        {
            let mut st = self.state.lock().expect("state");
            st.cost_usd = match (st.cost_usd, ar.cost_usd) {
                (Some(a), Some(b)) => Some(a + b),
                _ => None,
            };
            if failed {
                // A killed or failed agent may have left half its change: discard it and redo the task.
                st.log.push(format!(
                    "{}: agent {}; its work is discarded",
                    j.branch,
                    if ar.timed_out { "timed out".to_string() } else { format!("error: {}", ar.error.clone().unwrap_or_default()) }
                ));
                st.agent_failures += 1;
            }
            if let Some(d) = &ar.permission_denials {
                // Each did nothing: work the agent may still report as done (the goal check then finds it missing).
                st.log.push(format!("{} attempt {}: the agent's permission check denied {} tool call(s): {}", j.branch, ar.attempt, d.len(), d.join(" | ")));
            }
            st.agent_runs.push(ar);
        }
        if failed {
            let _turn = self.integrating.lock().expect("integrating");
            let give_up = j.attempt >= cfg.max_recoveries;
            let mut args = vec!["abort"];
            if give_up {
                args.push("--release");
            }
            args.extend(["--reason", "agent failed"]);
            self.mascc(&args, &j.wt);
            remove_workspace(run, &j);
            if give_up {
                self.state.lock().expect("state").given_up += 1;
            } else {
                let redo = self.fresh(&j.task, j.attempt + 1, None)?;
                self.state.lock().expect("state").queue.push_front(redo);
            }
            return Ok(());
        }
        // A landing that waits for a peer (warn+uncommitted) tries again, its turn given up meanwhile.
        loop {
            let turn = {
                let _turn = self.integrating.lock().expect("integrating");
                self.integrate_now(&j)?
            };
            match turn {
                Turn::Done => return Ok(()),
                Turn::Deferred => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }
}

use mascc_stig_git::githooks::shell_quote;

/// One live run: the workload, the agents (concurrently, up to cfg.agents), their integrations (one at a time), and the
/// measurements after it. The result is runs.json's object for the run.
pub fn live_run(cfg: &LiveConfig, runner: &AgentRunner) -> Result<Value, String> {
    let started_at = iso_now();
    let wl = live_workload(cfg.long_workload, cfg.variant, &cfg.long, cfg.seed, cfg.skew, cfg.tasks, cfg.test_seconds, cfg.coverage)?;
    let tasks: Vec<Task> = wl.workload.tasks.iter().filter(|t| cfg.only.as_ref().is_none_or(|o| o.contains(&t.id))).cloned().collect();
    let ids: HashSet<usize> = tasks.iter().map(|t| t.id).collect();
    let pairs: Vec<Pair> = wl.pairs.iter().filter(|p| ids.contains(&p.disruptor) && ids.contains(&p.feature)).cloned().collect();
    let mut rc = RunConfig::new(wl.workload.params.clone(), cfg.condition.clone(), cfg.agents, Reaction::Adapt);
    rc.reads = Some(cfg.reads.clone());
    rc.contention = Some("stall".into());
    rc.landing = Some(cfg.landing.clone());
    rc.trace = cfg.trace.clone();
    rc.bin = cfg.bin.clone();
    rc.delay_s = cfg.delay_s;
    rc.relevance = cfg.relevance.clone();
    let with_mascc = uses_mascc(&cfg.condition);
    if with_mascc && cfg.workspaces == "sandbox" {
        if cfg.trace.is_some() || cfg.delay_s.is_some() {
            return Err("--workspaces sandbox runs a coordinator and a gateway of its own: not with --trace or --delay".into());
        }
        rc.workspaces = crate::sim::Workspaces::Sandbox;
    }
    let mut run = Run::new(rc);
    match &cfg.person {
        Some(p) => {
            run.setup_person(&p.remote, &p.branch, &wl.workload.harness);
            *p.dirs.lock().unwrap_or_else(|e| e.into_inner()) = Some((run.root.clone(), run.main.clone(), run.home.clone()));
        }
        None => run.setup(&wl.workload.files, &wl.workload.harness, with_mascc),
    }
    if with_mascc {
        if let Err(e) = run.check_policy() {
            let _ = fs::remove_dir_all(&run.root);
            return Err(e);
        }
    }
    let workspaces = if with_mascc { cfg.workspaces.clone() } else { "git".into() };
    // An executable `mascc` that runs what run.cli() runs: the recorder (with --trace) or the executable. On the agents'
    // PATH for warn+uncommitted; the git hooks run it too.
    let wrapper = run.root.join("bin").join("mascc");
    let write_wrapper = |run: &Run| -> Result<(), String> {
        let (mut env, target) = match &run.recorder {
            Some(r) => (format!("export {}\n", r.shell_env()), r.shell_shim()),
            None => (String::new(), format!("\"{}\"", run.bin.display())),
        };
        if cfg.person.is_some() {
            // People's inner levels run side by side in one process: each one's git hooks find its own store here, not
            // in the process's environment.
            env += &format!("export MASCC_HOME={} MASCC_DAEMON=off MASCC_TEST_TIERS={}\n", shell_quote(&run.home.to_string_lossy()), crate::tiers_env());
        }
        fs::create_dir_all(wrapper.parent().expect("bin")).map_err(|e| e.to_string())?;
        fs::write(&wrapper, format!("#!/bin/sh\n{env}exec {target} \"$@\"\n")).map_err(|e| e.to_string())?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
    };
    let mut settings: Option<PathBuf> = None;
    if with_mascc {
        let file = run.root.join("hooks.json");
        let hooks = run.cli(&["setup", "--agent", if cfg.agent == Agent::Codex { "codex" } else { "claude-code" }, "--print"], &run.main);
        if hooks.code != 0 {
            return Err(format!("mascc setup: {}", hooks.stderr));
        }
        let text = match &run.recorder {
            Some(rec) => {
                // The build's hooks name its executable (as given, or resolved): route them through the recorder.
                let real = fs::canonicalize(&run.bin).unwrap_or_else(|_| run.bin.clone());
                let named = [run.bin.to_string_lossy().into_owned(), real.to_string_lossy().into_owned()].into_iter().find(|b| hooks.stdout.contains(b.as_str()));
                let Some(named) = named else {
                    return Err(format!("mascc setup --print: the hook commands do not name {}; cannot route them through the trace recorder", run.bin.display()));
                };
                rec.wrap_hook_settings(&hooks.stdout, &named)
            }
            None => hooks.stdout.clone(),
        };
        fs::write(&file, text).map_err(|e| e.to_string())?;
        settings = Some(file);
    }
    let mut agent_cfg = cfg.clone();
    if with_mascc && cfg.condition.uncommitted {
        write_wrapper(&run)?;
        agent_cfg.path_prefix = Some(wrapper.parent().expect("bin").to_path_buf());
    }
    let hooks_dir = run.main.join(".git").join("hooks");
    let mut env = EnvGuard(Vec::new());
    if with_mascc && cfg.condition.notify {
        // As in production (`mascc setup --git-hooks`): after each merge, rebase and commit, `mascc check --all --warn`
        // queues notes for the agents the change affects. The hooks run with the git process's environment, so the
        // harness's git commands need the run's MASCC_HOME.
        write_wrapper(&run)?;
        fs::create_dir_all(&hooks_dir).map_err(|e| e.to_string())?;
        for name in mascc_stig_git::githooks::GIT_HOOKS {
            let f = hooks_dir.join(name);
            let old = fs::read_to_string(&f).unwrap_or_default();
            let block = mascc_stig_git::githooks::git_hook_block(&shell_quote(&wrapper.to_string_lossy()));
            fs::write(&f, mascc_stig_git::githooks::with_block(&old, &block)).map_err(|e| e.to_string())?;
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        if cfg.person.is_none() {
            for (k, v) in run.trace_env() {
                env.set(&k, &v);
            }
            env.set("MASCC_HOME", &run.home.to_string_lossy());
            env.set("MASCC_DAEMON", "off");
            env.set("MASCC_TEST_TIERS", crate::tiers_env());
        }
    }
    let live = Live {
        cfg,
        run: &run,
        workspaces: workspaces.clone(),
        with_mascc,
        gated: with_mascc && (cfg.condition.si_gate || cfg.condition.ci_checks),
        merge_queue: !with_mascc && cfg.condition.ci_checks,
        state: Mutex::new(State { cost_usd: Some(0.0), ..State::default() }),
        integrating: Mutex::new(()),
    };
    {
        let mut st = live.state.lock().expect("state");
        for t in &tasks {
            st.queue.push_back(Job { task: t.clone(), attempt: 0, line: 0, kind: RunKind::Initial, text: String::new(), branch: String::new(), wt: PathBuf::new(), clone: false });
        }
    }
    let files: HashMap<String, String> = wl.workload.files.iter().cloned().collect();
    let error: Mutex<Option<String>> = Mutex::new(None);
    let live_ref = &live;
    let agent_cfg_ref = &agent_cfg;
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<()>();
        let mut active = 0usize;
        loop {
            while active < cfg.agents {
                let next = live_ref.state.lock().expect("state").queue.pop_front();
                let Some(job) = next else { break };
                let job = if job.wt.as_os_str().is_empty() {
                    match live_ref.fresh(&job.task, job.attempt, None) {
                        Ok(j) => j,
                        Err(e) => {
                            *error.lock().expect("error") = Some(e);
                            break;
                        }
                    }
                } else {
                    job
                };
                {
                    let mut st = live_ref.state.lock().expect("state");
                    let now = now_ms();
                    let t0 = *st.t0.get_or_insert(now);
                    st.agent_starts.push(json!({"task": job.task.id, "attempt": job.attempt, "atMs": num(Some(now - t0))}));
                }
                let original = (job.task.kind == TaskKind::Disruptor).then(|| files.get(&crate::text::watched_file(&job.task)).cloned()).flatten();
                let tx = tx.clone();
                let (home, settings, error) = (&run.home, settings.as_deref(), &error);
                s.spawn(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| live_ref.agent_job_with(agent_cfg_ref, job, runner, home, settings, original)));
                    match outcome {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => *error.lock().expect("error") = Some(e),
                        Err(p) => {
                            let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "a panic".into());
                            *error.lock().expect("error") = Some(msg);
                        }
                    }
                    let _ = tx.send(());
                });
                active += 1;
            }
            if active == 0 {
                break;
            }
            let _ = rx.recv();
            active -= 1;
            if error.lock().expect("error").is_some() {
                // Let the running agents finish, start no more.
                while active > 0 {
                    let _ = rx.recv();
                    active -= 1;
                }
                break;
            }
        }
    });
    if let Some(e) = error.into_inner().expect("error") {
        return Err(e);
    }
    let mut st = live.state.into_inner().expect("state");
    let t0 = st.t0.unwrap_or_else(now_ms);
    // The git hooks would queue notes for the probes' merges below: the run is over, so take them out.
    if with_mascc && cfg.condition.notify {
        for h in mascc_stig_git::githooks::GIT_HOOKS {
            let _ = fs::remove_file(hooks_dir.join(h));
        }
    }
    finish(cfg, &mut run, &mut st, t0, &tasks, &pairs, &wl, settings.as_deref(), with_mascc, &workspaces, started_at)
}

impl Live<'_> {
    fn agent_job_with(&self, cfg: &LiveConfig, j: Job, runner: &AgentRunner, home: &Path, settings: Option<&Path>, original: Option<String>) -> Result<(), String> {
        // The agents get agent_cfg (with the PATH prefix); the harness keeps cfg.
        let wrapped = |c: &AgentCall| {
            runner(&AgentCall { cfg, home: c.home, settings: c.settings, wt: c.wt, task: c.task, attempt: c.attempt, kind: c.kind, text: c.text, transcript: c.transcript, env: c.env })
        };
        self.agent_job(j, &wrapped, home, settings, original)
    }
}

fn transcript_text(cfg: &LiveConfig, rel: &str) -> Option<String> {
    let (dir, _) = cfg.transcripts.as_ref()?;
    fs::read_to_string(dir.parent()?.join(rel)).ok()
}

/// What the model's context had, to look for a delivered warning in: for Claude, its session file kept next to the
/// transcript (`….session.jsonl`, which has the hooks' additionalContext; its stream-json output has not), else the
/// transcript.
fn context_text(cfg: &LiveConfig, rel: &str) -> Option<String> {
    let session = crate::transcripts::session_file_of(rel);
    transcript_text(cfg, &session).or_else(|| transcript_text(cfg, rel))
}

/// The store's answers, read after the run (read-only, waiting for a hook still writing).
struct Store {
    db: rusqlite::Connection,
}

impl Store {
    fn open(state_dir: &Path) -> Result<Store, String> {
        let db = rusqlite::Connection::open_with_flags(state_dir.join("state.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
        db.busy_timeout(Duration::from_millis(10_000)).map_err(|e| e.to_string())?;
        Ok(Store { db })
    }
    fn n(&self, sql: &str) -> f64 {
        self.db.query_row(sql, [], |r| r.get::<_, f64>(0)).unwrap_or(0.0)
    }
    fn rows(&self, sql: &str, cols: usize) -> Vec<Vec<rusqlite::types::Value>> {
        let Ok(mut st) = self.db.prepare(sql) else { return Vec::new() };
        st.query_map([], |r| (0..cols).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<Result<Vec<_>, _>>())
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    }
}

fn sv(v: &rusqlite::types::Value) -> Option<String> {
    match v {
        rusqlite::types::Value::Text(s) => Some(s.clone()),
        rusqlite::types::Value::Integer(i) => Some(i.to_string()),
        rusqlite::types::Value::Real(f) => Some(js_num(*f)),
        _ => None,
    }
}

fn fv(v: &rusqlite::types::Value) -> Option<f64> {
    match v {
        rusqlite::types::Value::Integer(i) => Some(*i as f64),
        rusqlite::types::Value::Real(f) => Some(*f),
        rusqlite::types::Value::Text(s) => s.parse().ok(),
        _ => None,
    }
}

/// `path.relative(from, to)` for absolute paths.
fn relative(from: &str, to: &str) -> String {
    let f: Vec<&str> = from.split('/').filter(|x| !x.is_empty()).collect();
    let t: Vec<&str> = to.split('/').filter(|x| !x.is_empty()).collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; f.len() - common];
    parts.extend(&t[common..]);
    parts.join("/")
}

#[allow(clippy::too_many_arguments)]
fn finish(
    cfg: &LiveConfig,
    run: &mut Run,
    st: &mut State,
    t0: f64,
    tasks: &[Task],
    pairs: &[Pair],
    wl: &LiveWorkload,
    settings: Option<&Path>,
    with_mascc: bool,
    workspaces: &str,
    started_at: String,
) -> Result<Value, String> {
    let long = cfg.long_workload;
    let gated = with_mascc && (cfg.condition.si_gate || cfg.condition.ci_checks);
    let landed: Vec<(i64, Option<i64>)> = st.landings.iter().map(|(t, _, _, l)| (*t, Some(*l))).collect();
    let waste = serde_json::to_value(wasted_work(&st.agent_runs, &landed)).expect("JSON");
    // Every task correctly on main: the oracle passes, and every task landed (or had nothing to change); with the long
    // workload, each task's change is on main (the hidden goal check).
    let green = run.oracle(None).0;
    let mut goals = Map::new();
    let all_correct = if long {
        goals = goals_on(run, &run.main);
        green && tasks.iter().all(|t| goals.get(&t.id.to_string()) == Some(&json!(true)))
    } else {
        let done: HashSet<i64> = st.integrations.iter().filter(|e| e.3 == "landed" || e.3 == "no change").map(|e| e.0).collect();
        green && tasks.iter().all(|t| done.contains(&(t.id as i64)))
    };
    let runs_json: Vec<Value> = st.agent_runs.iter().map(|a| serde_json::to_value(a).expect("JSON")).collect();
    let landings_json: Vec<Value> =
        st.landings.iter().map(|(t, a, at, l)| json!({"task": t, "attempt": a, "atMs": num(Some(*at)), "line": l})).collect();
    let counts = json!({"correct": st.correct, "broken": st.broken, "brokenFixed": st.broken_fixed, "conflicts": st.conflicts, "rejections": st.rejections,
                        "givenUp": st.given_up, "brokenPassedVisible": st.broken_passed_visible});
    let metrics = report::metrics(&runs_json, &st.agent_starts, &landings_json, &counts, Some(&waste), Some(all_correct));

    // The rejection probes, now that nothing they do can count in the run's times.
    let mut probes = Vec::new();
    let (mut probed, mut would_pass) = (0u64, 0u64);
    for (n, (task, attempt)) in st.probes.clone().into_iter().enumerate() {
        let (Some(main), Some(tip)) = (pinned(run, &format!("refs/probes/{n}/main")), pinned(run, &format!("refs/probes/{n}/tip"))) else {
            // Never pinned (the workspace's HEAD could not be read or fetched): the probe's answer is unknown.
            st.log.push(format!("probe t{task} attempt {attempt}: unknown (main or the branch tip was not pinned)"));
            probes.push(json!({"task": task, "attempt": attempt, "main": null, "tip": null, "wouldPass": null, "unknown": true, "atMs": num(Some(now_ms() - t0))}));
            continue;
        };
        let at = now_ms() - t0;
        let wp = probe(run, &main, &tip, &|_| true);
        if let Some(w) = wp {
            probed += 1;
            if w {
                would_pass += 1;
            }
        }
        st.log.push(format!(
            "probe t{task} attempt {attempt}: {}",
            match wp {
                None => "would conflict",
                Some(true) => "tests would have passed",
                Some(false) => "would have broken main",
            }
        ));
        probes.push(json!({"task": task, "attempt": attempt, "main": main, "tip": tip, "wouldPass": wp, "atMs": num(Some(at))}));
    }
    // A goal missing at the end: lost after its landing, or never there?
    let mut landed_goals = Map::new();
    if long {
        let ids: Vec<usize> = tasks.iter().map(|t| t.id).collect();
        let at_landing = |id: usize| {
            let r = format!("refs/probes/landed/{id}");
            git_ok(&run.main, &["rev-parse", "-q", "--verify", &r]).then(|| goals_at(run, &r).get(&id.to_string()) == Some(&json!(true)))
        };
        let (m, log) = goals_at_landing(&ids, &goals, &at_landing);
        landed_goals = m;
        st.log.extend(log);
    }

    let mut notes: Vec<Note> = Vec::new();
    let mut seen_at: HashMap<usize, (String, usize, Agent)> = HashMap::new();
    let mut calls: HashMap<(i64, i64), Vec<f64>> = HashMap::new();
    let mut feature_writes: HashMap<i64, Vec<(f64, String)>> = HashMap::new();
    let mut measured = Map::new();
    let mut uncommitted = json!({"reads": 0, "perTask": {}, "warningReads": 0, "dependencies": 0, "dependenciesBySource": {"command": 0, "warning": 0},
                                 "waits": st.waits, "warnedChanged": 0, "warnedDropped": 0});
    let mut sync = Value::Null;
    if with_mascc {
        // Observability and notices, from mascc's store.
        let db = Store::open(&run.state_dir())?;
        measured.insert("calls".into(), num(Some(db.n("SELECT COUNT(*) FROM call WHERE status = 'ok'"))));
        measured.insert("bashCalls".into(), num(Some(db.n("SELECT COUNT(*) FROM call WHERE status = 'ok' AND tool_name = 'Bash'"))));
        measured.insert("readsObserved".into(), num(Some(db.n("SELECT COUNT(*) FROM access WHERE mode = 'read'"))));
        // Advice a refresh by mascc answered before it was shown is marked delivered, superseded: not a delivery.
        let shown = "n.delivered_at IS NOT NULL AND json_extract(n.detail_json, '$.superseded') IS NULL";
        measured.insert("noticesDelivered".into(), num(Some(db.n(&format!("SELECT COUNT(*) FROM notification n WHERE {shown}")))));
        let rows = db.rows(
            &format!(
                "SELECT n.delivered_at, n.kind, n.severity, n.path, n.message, n.hook_ms, COALESCE(t.locator, (SELECT w.locator FROM workspace w WHERE w.id = c.workspace_id)),
                        json_extract(n.detail_json, '$.delivered.chars'), json_extract(n.detail_json, '$.delivered.tokens'),
                        json_extract(n.detail_json, '$.delivered.deliveryChars'), json_extract(n.detail_json, '$.delivered.deliveryTokens'),
                        json_extract(n.detail_json, '$.precision')
                 FROM notification n LEFT JOIN txn_workspace t ON t.id = n.recipient_txn LEFT JOIN call c ON c.id = n.delivered_call
                 WHERE {shown} ORDER BY n.delivered_at, n.id"
            ),
            12,
        );
        let timeout_ms = settings.and_then(|s| fs::read_to_string(s).ok()).and_then(|s| hook_timeout_ms(&s));
        let mut nth: HashMap<String, usize> = HashMap::new();
        for r in rows {
            let wt = sv(&r[6]);
            let Some(&(task, line)) = wt.as_ref().and_then(|w| st.owner.get(w)) else { continue };
            let path = sv(&r[3]).map(|p| match &wt {
                Some(w) if p.starts_with('/') => relative(w, &p),
                _ => p,
            });
            let message = sv(&r[4]).unwrap_or_default();
            let hook_ms = fv(&r[5]);
            let mut note = Note {
                task,
                line,
                at_ms: fv(&r[0]).unwrap_or(0.0) - t0,
                kind: sv(&r[1]).unwrap_or_default(),
                severity: sv(&r[2]).unwrap_or_default(),
                path,
                message: message.clone(),
                hook_ms,
                timed_out: hook_timed_out(hook_ms, timeout_ms),
                in_context: None,
                delivered: fv(&r[7]).zip(fv(&r[8])),
                delivery: fv(&r[9]).zip(fv(&r[10])),
                matched: sv(&r[11]),
            };
            // The agent run it was delivered to (the attempt's latest run started before it), and its transcript.
            let ar = st
                .agent_runs
                .iter()
                .filter(|a| a.task == task && a.line.unwrap_or(0) == line && a.at_ms.unwrap_or(0.0) <= note.at_ms)
                .max_by(|a, b| a.at_ms.unwrap_or(0.0).partial_cmp(&b.at_ms.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
            if let Some(ar) = ar {
                if let Some(text) = ar.transcript.as_deref().and_then(|t| context_text(cfg, t)) {
                    let agent = ar.agent.unwrap_or(cfg.agent);
                    let key = format!("{}\0{}", ar.transcript.clone().unwrap_or_default(), js_slice(&message, 0, 80));
                    let k = *nth.get(&key).unwrap_or(&0);
                    nth.insert(key, k + 1);
                    let (in_context, l) = find_warning(agent, Some(&text), &message, k);
                    note.in_context = in_context;
                    if let Some(l) = l {
                        seen_at.insert(notes.len(), (text, l, agent));
                    }
                }
            }
            notes.push(note);
        }
        for r in db.rows("SELECT c.ts_pre, (SELECT w.locator FROM workspace w WHERE w.id = c.workspace_id) FROM call c WHERE c.status = 'ok' AND c.ts_pre IS NOT NULL", 2) {
            if let Some(&(task, line)) = sv(&r[1]).as_ref().and_then(|w| st.owner.get(w)) {
                calls.entry((task, line)).or_default().push(fv(&r[0]).unwrap_or(0.0) - t0);
            }
        }
        // Refreshes by mascc (warn+sync), and the ones it skipped, by reason.
        let mut skipped = Map::new();
        for r in db.rows(
            "SELECT json_extract(detail_json, '$.reason'), json_extract(detail_json, '$.detail'),
                    COUNT(DISTINCT txn_id || ':' || COALESCE(json_extract(detail_json, '$.tip'), ''))
             FROM txn_event WHERE kind = 'refresh_skip' GROUP BY 1, 2 ORDER BY 1, 2",
            3,
        ) {
            let key = report::skip_key(&sv(&r[0]).unwrap_or_else(|| "null".into()), sv(&r[1]).as_deref());
            let n = skipped.get(&key).and_then(Value::as_f64).unwrap_or(0.0) + fv(&r[2]).unwrap_or(0.0);
            skipped.insert(key, num(Some(n)));
        }
        sync = json!({"auto": num(Some(db.n("SELECT COUNT(*) FROM txn_event WHERE kind = 'refresh' AND json_extract(detail_json, '$.origin') = 'mascc'"))), "skipped": skipped});
        // Each task's writes with their text, for the time from a disruptor's landing to its feature's first adapting edit.
        for r in db.rows(
            "SELECT COALESCE(c.ts_post, c.ts_pre) AS ts, (SELECT w.locator FROM workspace w WHERE w.id = c.workspace_id), c.input_json, json_extract(a.detail_json, '$.text')
             FROM access a JOIN call c ON c.id = a.call_id WHERE a.mode = 'write' AND c.status = 'ok' ORDER BY ts",
            4,
        ) {
            if let Some(&(task, _)) = sv(&r[1]).as_ref().and_then(|w| st.owner.get(w)) {
                feature_writes.entry(task).or_default().push((fv(&r[0]).unwrap_or(0.0) - t0, write_text(sv(&r[2]).as_deref(), sv(&r[3]).as_deref())));
            }
        }
        // mascc diff --uncommitted: reads per task, dependencies, and the dependent agents warned about a change or drop.
        let task_of = |wt: Option<String>| wt.and_then(|w| st.owner.get(&w).map(|o| o.0));
        let (mut reads, mut per_task) = (0.0, Map::new());
        for r in db.rows("SELECT t.locator, COUNT(*) FROM peek p JOIN txn_workspace t ON t.id = p.txn_id WHERE p.source = 'command' GROUP BY p.txn_id", 2) {
            let n = fv(&r[1]).unwrap_or(0.0);
            reads += n;
            if let Some(task) = task_of(sv(&r[0])) {
                let k = task.to_string();
                let m = per_task.get(&k).and_then(Value::as_f64).unwrap_or(0.0) + n;
                per_task.insert(k, num(Some(m)));
            }
        }
        let deps = db.n("SELECT COUNT(*) FROM peek_dep");
        let warning_deps = db.n("SELECT COUNT(*) FROM peek_dep d JOIN peek p ON p.id = d.peek_id WHERE p.source = 'warning'");
        let mut dep_sources: HashMap<i64, Vec<String>> = HashMap::new();
        for r in db.rows("SELECT t.locator, COALESCE(p.source, 'command') FROM peek_dep d JOIN txn_workspace t ON t.id = d.txn_id LEFT JOIN peek p ON p.id = d.peek_id", 2) {
            if let Some(task) = task_of(sv(&r[0])) {
                let s = dep_sources.entry(task).or_default();
                let src = sv(&r[1]).unwrap_or_default();
                if !s.contains(&src) {
                    s.push(src);
                }
            }
        }
        let mut waits = st.waits.clone();
        for w in &mut waits {
            if w.contains_key("source") {
                continue;
            }
            let task = w.get("task").and_then(Value::as_i64).unwrap_or(-1);
            let src = match dep_sources.get(&task) {
                None => "other".to_string(),
                Some(s) if s.len() > 1 => "both".to_string(),
                Some(s) => s[0].clone(),
            };
            w.insert("source".into(), json!(src));
        }
        let warned = db.rows(
            "SELECT DISTINCT t.locator, CASE WHEN n.coalesce_key LIKE 'peek:dropped:%' THEN 'dropped' ELSE 'changed' END
             FROM notification n JOIN txn_workspace t ON t.id = n.recipient_txn WHERE n.coalesce_key LIKE 'peek:%' AND n.delivered_at IS NOT NULL",
            2,
        );
        let count = |why: &str| {
            let set: HashSet<String> =
                warned.iter().filter(|w| sv(&w[1]).as_deref() == Some(why)).map(|w| task_of(sv(&w[0])).map(|t| t.to_string()).or(sv(&w[0])).unwrap_or_default()).collect();
            set.len()
        };
        uncommitted = json!({"reads": num(Some(reads)), "perTask": per_task, "warningReads": num(Some(db.n("SELECT COUNT(*) FROM peek WHERE source = 'warning'"))),
            "dependencies": num(Some(deps)), "dependenciesBySource": {"command": num(Some(deps - warning_deps)), "warning": num(Some(warning_deps))},
            "waits": waits, "warnedChanged": count("changed"), "warnedDropped": count("dropped")});
    }
    // Git commands the agent's sandbox denied (Codex transcripts): such a run measures the sandbox, not mascc.
    let denials = if cfg.transcripts.is_some() { report::run_denials(&runs_json, &|rel| transcript_text(cfg, rel)) } else { None };

    // Time to awareness and adaptation, for each known pair (waste.rs), probed now, off the clock.
    let mut events: Vec<AwarenessEvent> = notes.iter().map(|n| AwarenessEvent { task: n.task, kind: AwarenessKind::Note, at_ms: n.at_ms, path: n.path.clone() }).collect();
    for e in &st.integrations {
        let kind = match e.3 {
            "broken" => Some(AwarenessKind::Oracle),
            "conflict" => Some(AwarenessKind::Conflict),
            "rejected" => Some(AwarenessKind::Rejection),
            "queue" => Some(AwarenessKind::Queue),
            _ => None,
        };
        if let Some(kind) = kind {
            events.push(AwarenessEvent { task: e.0, kind, at_ms: e.4, path: None });
        }
    }
    let mut pair_results: Vec<Value> = Vec::new();
    for p in pairs {
        let d = st.disruptor_landed.get(&p.disruptor).cloned();
        let fl = st.landings.iter().find(|l| l.0 == p.feature as i64).cloned();
        let times = PairTimes {
            write_ms: st.writes.get(&p.disruptor).copied(),
            land_ms: d.as_ref().map(|x| x.0),
            first_integration_ms: st.first_integration.get(&p.feature).copied(),
            feature_land_ms: fl.map(|l| l.2),
            paths: d.as_ref().map(|x| x.1.clone()).unwrap_or_default(),
        };
        let aw = pair_awareness(p.feature as i64, &times, &events);
        let mut ex = (None, None);
        if let (Some(fl), Order::DisruptorFirst) = (fl, aw.order) {
            let line = fl.3;
            let iv: Vec<(f64, f64)> = st
                .agent_runs
                .iter()
                .filter(|a| a.task == p.feature as i64 && a.line.unwrap_or(0) == line)
                .map(|a| (a.at_ms.unwrap_or(0.0), a.at_ms.unwrap_or(0.0) + a.ms))
                .collect();
            let c = calls.get(&(p.feature as i64, line)).cloned().unwrap_or_default();
            ex = exposure(&iv, with_mascc.then_some(c.as_slice()), times.write_ms, aw.aware.map(|a| a.at_ms));
        }
        let (mut adapted, mut brought) = (Value::Null, Value::Null);
        if let (Some(_), Order::DisruptorFirst, Some(w), Some(fi)) = (&d, aw.order, times.write_ms, times.first_integration_ms) {
            // Unknown (null) when a ref was never pinned.
            let pins = (pinned(run, &format!("refs/probes/disrupted/{}", p.disruptor)), pinned(run, &format!("refs/probes/first/{}", p.feature)));
            if let (true, (Some(d_main), Some(f_tip))) = (fi >= w, pins) {
                let feature = p.feature.to_string();
                adapted = json!(probe(run, &d_main, &f_tip, &|dir| goals_on(run, dir).get(&feature) == Some(&json!(true))).unwrap_or(false));
                brought = json!(git_ok(&run.main, &["merge-base", "--is-ancestor", &d_main, &f_tip]));
            }
        }
        // The feature's warnings about the change: did one reach the model, and what did the agent say next?
        let warned: Vec<usize> = notes
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.task == p.feature as i64
                    && times.write_ms.is_some_and(|w| n.at_ms >= w)
                    && (times.paths.is_empty() || n.path.as_ref().is_some_and(|x| times.paths.contains(x)))
            })
            .map(|(i, _)| i)
            .collect();
        let seen = warned.iter().find(|i| notes[**i].in_context == Some(true)).copied();
        let warning_in_context = if seen.is_some() {
            json!(true)
        } else if warned.iter().any(|i| notes[*i].in_context == Some(false)) {
            json!(false)
        } else {
            Value::Null
        };
        let after = seen.and_then(|i| seen_at.get(&i)).and_then(|(text, line, agent)| next_agent_text(*agent, text, *line, 300));
        let disruptor_first = d.is_some() && aw.order == Order::DisruptorFirst;
        let adapt_from_land = if with_mascc && disruptor_first {
            let dl = d.as_ref().map(|x| x.0).unwrap_or(0.0);
            feature_writes.get(&(p.feature as i64)).and_then(|ws| ws.iter().find(|(at, text)| *at >= dl && adapts_to(&p.helper, p.change, p.revised, text))).map(|(at, _)| at - dl)
        } else {
            None
        };
        // Feature-first (the second lander): how the disruptor learned of the feature's new calls, and whether it had
        // updated them before it integrated.
        let mut callers: Option<(Option<(&'static str, f64)>, Value)> = None;
        if let (Order::FeatureFirst, Some(fl)) = (aw.order, fl) {
            let mut told: Vec<(&'static str, f64)> = Vec::new();
            if with_mascc {
                for n in &notes {
                    if n.task == p.disruptor as i64 {
                        if let Some(by) = callers_note(&n.kind, &n.message, &p.helper) {
                            told.push((by, n.at_ms));
                        }
                    }
                }
            }
            for e in &st.integrations {
                if e.0 != p.disruptor as i64 || e.4 < fl.2 {
                    continue;
                }
                if e.3 == "broken" {
                    told.push(("oracle", e.4));
                }
                if e.3 == "rejected"
                    && st.rejection_details.iter().any(|r| {
                        r["task"].as_i64() == Some(e.0) && r["attempt"].as_i64() == Some(e.1) && report::arr(r, "findings").iter().any(|f| f["kind"] == "write_skew" && f["direction"] == "outgoing")
                    })
                {
                    told.push(("rejection", e.4));
                }
            }
            told.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            let mut disruptor_adapted = Value::Null;
            if let Some(df) = st.first_integration.get(&p.disruptor).copied() {
                let pins = (pinned(run, &format!("refs/probes/featured/{}", p.feature)), pinned(run, &format!("refs/probes/first/{}", p.disruptor)));
                if let (true, (Some(f_main), Some(d_tip))) = (df >= fl.2, pins) {
                    let disruptor = p.disruptor.to_string();
                    disruptor_adapted = json!(probe(run, &f_main, &d_tip, &|dir| goals_on(run, dir).get(&disruptor) == Some(&json!(true))).unwrap_or(false));
                }
            }
            callers = Some((told.first().copied(), disruptor_adapted));
        }
        let mut m = pair_json(p);
        m.insert("order".into(), json!(aw.order.as_str()));
        m.insert("writeMs".into(), num(times.write_ms));
        m.insert("landMs".into(), num(times.land_ms));
        m.insert("firstIntegrationMs".into(), num(times.first_integration_ms));
        m.insert("aware".into(), aw.aware.map(|a| json!({"kind": a.kind.as_str(), "atMs": num(Some(a.at_ms))})).unwrap_or(Value::Null));
        m.insert("fromWriteMs".into(), num(aw.from_write_ms));
        m.insert("fromLandMs".into(), num(aw.from_land_ms));
        m.insert("notedBeforeIntegration".into(), json!(aw.noted_before_integration));
        m.insert("adapted".into(), adapted.clone());
        m.insert("broughtMainIn".into(), brought);
        m.insert("exposedShareTime".into(), num(ex.0));
        m.insert("exposedShareCalls".into(), num(ex.1));
        m.insert("adaptFromLandMs".into(), num(adapt_from_land));
        m.insert("warningInContext".into(), warning_in_context);
        m.insert("afterWarning".into(), after.map(Value::String).unwrap_or(Value::Null));
        let fl_at = fl.map(|l| l.2).unwrap_or(0.0);
        if let Some((first, da)) = &callers {
            m.insert("callersToldBy".into(), first.map(|f| json!(f.0)).unwrap_or(Value::Null));
            m.insert("callersToldMs".into(), num(first.map(|f| f.1)));
            m.insert("callersFromFeatureLandMs".into(), num(first.map(|f| f.1 - fl_at)));
            m.insert("disruptorAdapted".into(), da.clone());
        }
        let s = |ms: Option<f64>| ms.map(|x| format!("{} s", fixed(x / 1000.0, 1))).unwrap_or_else(|| "—".into());
        let adapted_text = match adapted {
            Value::Bool(true) => "adapted before integrating",
            Value::Bool(false) => "not adapted before integrating",
            _ => "",
        };
        let mut line = format!(
            "pair t{} ({} {}) → t{}: {}; told by {} {} after the write, {} after the landing; {adapted_text}",
            p.disruptor,
            p.change.as_str(),
            p.helper,
            p.feature,
            aw.order.as_str(),
            aw.aware.map(|a| a.kind.as_str()).unwrap_or("nothing"),
            s(aw.from_write_ms),
            s(aw.from_land_ms)
        );
        if aw.order == Order::FeatureFirst {
            let (first, da) = callers.clone().unwrap_or((None, Value::Null));
            line += &format!(
                "; the disruptor learned of the new calls by {} {} after the feature landed{}",
                first.map(|f| f.0).unwrap_or("nothing"),
                s(first.map(|f| f.1 - fl_at)),
                match da {
                    Value::Bool(true) => ", and had updated them before integrating",
                    Value::Bool(false) => ", and had not updated them before integrating",
                    _ => "",
                }
            );
        }
        st.log.push(line);
        pair_results.push(Value::Object(m));
    }
    let mut broken_by_order = Value::Null;
    if !pairs.is_empty() {
        let (mut ff, mut df, mut other) = (0, 0, 0);
        let order_of = |p: &Value| report::s(p, "order").to_string();
        for e in st.integrations.iter().filter(|e| e.3 == "broken") {
            if pair_results.iter().any(|p| order_of(p) == "feature-first" && p["disruptor"].as_i64() == Some(e.0)) {
                ff += 1;
            } else if pair_results.iter().any(|p| order_of(p) == "disruptor-first" && p["feature"].as_i64() == Some(e.0)) {
                df += 1;
            } else {
                other += 1;
            }
        }
        broken_by_order = json!({"featureFirst": ff, "disruptorFirst": df, "other": other});
    }
    let (mut verdict_rc, mut verdict_rs, mut violations) = (Value::Null, Value::Null, 0usize);
    if gated {
        let h = run.cli(&["history", "--json", "--committed", "--granularity", "range", "--reads", "read-committed"], &run.main);
        if h.code == 0 {
            verdict_rc = serde_json::from_str::<Value>(&h.stdout).ok().map(|j| j["verdict"].clone()).unwrap_or(Value::Null);
        }
        let rh = run.cli(&["history", "--json", "--committed", "--granularity", "range", "--reads", "read-set"], &run.main);
        if rh.code == 0 {
            if let Ok(j) = serde_json::from_str::<Value>(&rh.stdout) {
                verdict_rs = j["verdict"].clone();
                violations = j["readVersion"]["violations"].as_array().map_or(0, Vec::len);
            }
        }
    }
    let name: String = cfg.condition.name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let name = Regex::new("-+").expect("regex").replace_all(&name, "-").into_owned();
    run.finish_trace(
        &format!("live-{}-{name}-seed{}", cfg.agent.as_str(), cfg.seed),
        &format!("mascc-bench live: agent {}, model {}, condition {}, seed {}", cfg.agent.as_str(), cfg.model, cfg.condition.name, cfg.seed),
    )?;

    // runs.json's object, in live.ts's key order.
    let mut r = Map::new();
    let put = |r: &mut Map<String, Value>, k: &str, v: Value| {
        r.insert(k.to_string(), v);
    };
    put(&mut r, "agent", json!(cfg.agent.as_str()));
    put(&mut r, "condition", json!(cfg.condition.name));
    put(&mut r, "mascc", json!(with_mascc));
    put(&mut r, "seed", json!(cfg.seed));
    put(&mut r, "skew", num(Some(cfg.skew)));
    put(&mut r, "testSeconds", num(Some(wl.workload.params.test_seconds.unwrap_or(0.0))));
    put(&mut r, "coverage", num(Some(wl.workload.params.coverage.unwrap_or(1.0))));
    if let Some(d) = cfg.delay_s {
        put(&mut r, "delayS", num(Some(d)));
    }
    if let Some(m) = &cfg.relevance {
        put(&mut r, "relevance", json!(m));
    }
    put(&mut r, "visibleTests", json!(wl.workload.visible_tests));
    put(&mut r, "model", json!(cfg.model));
    if cfg.agent == Agent::Claude {
        put(&mut r, "allowlistVersion", json!(ALLOWLIST_VERSION));
    }
    put(&mut r, "tasks", json!(tasks.len()));
    put(&mut r, "correct", json!(st.correct));
    put(&mut r, "broken", json!(st.broken));
    put(&mut r, "brokenPassedVisible", json!(st.broken_passed_visible));
    put(&mut r, "rejections", json!(st.rejections));
    put(&mut r, "conflicts", json!(st.conflicts));
    put(&mut r, "givenUp", json!(st.given_up));
    put(&mut r, "rejectionsThatWouldHavePassed", json!(would_pass));
    put(&mut r, "rejectionsProbed", json!(probed));
    put(&mut r, "agentRuns", Value::Array(runs_json));
    put(&mut r, "costUsd", num(st.cost_usd));
    for k in ["calls", "bashCalls"] {
        put(&mut r, k, measured.get(k).cloned().unwrap_or(Value::Null));
    }
    for k in ["readsObserved", "noticesDelivered"] {
        put(&mut r, k, measured.get(k).cloned().unwrap_or(json!(0)));
    }
    put(&mut r, "committedVerdictReadCommitted", verdict_rc);
    put(&mut r, "committedVerdictReadSet", verdict_rs);
    put(&mut r, "readVersionViolations", json!(violations));
    put(&mut r, "partials", json!(st.partials));
    put(&mut r, "agentFailures", json!(st.agent_failures));
    put(&mut r, "reads", json!(cfg.reads));
    put(&mut r, "landing", json!(cfg.landing));
    put(&mut r, "workspaces", json!(workspaces));
    put(&mut r, "rejectionDetails", Value::Array(st.rejection_details.clone()));
    put(&mut r, "probes", Value::Array(probes));
    put(&mut r, "brokenFixed", json!(st.broken_fixed));
    put(&mut r, "agentStarts", Value::Array(st.agent_starts.clone()));
    put(&mut r, "landings", Value::Array(landings_json));
    put(&mut r, "metrics", Value::Object(metrics));
    put(&mut r, "log", json!(st.log));
    put(&mut r, "startedAt", json!(started_at));
    put(&mut r, "endedAt", json!(""));
    put(&mut r, "workload", json!(if long { cfg.variant.as_str() } else { "default" }));
    if long {
        put(&mut r, "long", wl.long.as_ref().map(long_json).unwrap_or(Value::Null));
        put(&mut r, "pairs", Value::Array(pair_results));
        put(&mut r, "goals", Value::Object(goals));
        put(&mut r, "goalsAtLanding", Value::Object(landed_goals));
    }
    put(&mut r, "integrations", json!(st.integrations.iter().map(|e| json!({"task": e.0, "attempt": e.1, "line": e.2, "outcome": e.3, "atMs": num(Some(e.4))})).collect::<Vec<_>>()));
    put(&mut r, "notes", json!(notes.iter().map(Note::to_json).collect::<Vec<_>>()));
    if with_mascc {
        put(&mut r, "uncommitted", uncommitted);
    }
    put(&mut r, "waste", waste);
    if with_mascc {
        put(&mut r, "sync", sync);
    }
    if let Some(d) = denials {
        put(&mut r, "sandboxDenials", Value::Array(d));
    }
    if !broken_by_order.is_null() {
        put(&mut r, "brokenByOrder", broken_by_order);
    }
    if cfg.keep {
        put(&mut r, "repo", json!(run.root.to_string_lossy()));
    } else {
        let _ = fs::remove_dir_all(&run.root);
    }
    put(&mut r, "endedAt", json!(iso_now()));
    Ok(Value::Object(r))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The delay sweep's missing feature (delay-claude, warn+check seed 2, delay 0): t2's goal was missing at the end,
    // and it was missing already where t2's own landing left main (a denied write, never made). That is the agent's
    // incomplete work, not a lost update; a goal that held at its landing and is gone at the end is one.
    #[test]
    fn a_goal_missing_at_the_end_is_checked_where_its_landing_left_main() {
        let goals: Map<String, Value> = [("0", true), ("1", true), ("2", false), ("3", false), ("4", false)].iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        let at_landing = |id: usize| match id {
            2 => Some(false), // incomplete when it landed
            3 => Some(true),  // removed by a later landing
            _ => None,        // never landed
        };
        let (m, log) = goals_at_landing(&[0, 1, 2, 3, 4], &goals, &at_landing);
        assert_eq!(Value::Object(m), json!({"2": false, "3": true}));
        assert_eq!(log.len(), 2);
        assert!(log[0].starts_with("goal t2: missing already") && log[0].contains("not a lost update"), "{log:?}");
        assert!(log[1].starts_with("goal t3: on main when t3 landed") && log[1].contains("(lost update)"), "{log:?}");
    }

    // TS: 'the condition order is counterbalanced: a Latin square when the blocks allow it, else a seeded shuffle'
    #[test]
    fn the_condition_order_is_counterbalanced() {
        let conds: Vec<String> = ["none", "none+ci", "baseline", "check"].iter().map(|s| s.to_string()).collect();
        let mut sorted = conds.clone();
        sorted.sort();
        let (method, latin) = run_order(&conds, 8, 1);
        assert!(method.contains("latin square"));
        for o in &latin {
            let mut s = o.clone();
            s.sort();
            assert_eq!(s, sorted);
        }
        for pos in 0..conds.len() {
            for c in &conds {
                assert_eq!(latin.iter().filter(|o| &o[pos] == c).count(), 2);
            }
        }
        let (method, shuffled) = run_order(&conds, 6, 3);
        assert!(method.contains("seeded shuffle"));
        assert_eq!(shuffled.len(), 6);
        assert_eq!(run_order(&conds, 6, 3).1, shuffled, "the same seed gives the same order");
        assert!(shuffled.iter().map(|o| o.join(",")).collect::<HashSet<_>>().len() > 1);
        assert!(shuffled.iter().map(|o| o[0].clone()).collect::<HashSet<_>>().len() > 1);
    }

    // TS: 'the load check: other agents and test runs count, this process, its children and its ancestors do not'
    #[test]
    fn the_load_check() {
        let ps = [
            "  1     0 /sbin/launchd",
            " 10     1 /bin/zsh",
            " 11    10 claude -p run the benchmark",
            " 12    11 node dist/bench/live.js",
            " 13    12 claude -p --output-format json",
            " 14    13 python3 run_tests.py",
            " 20     1 /usr/local/bin/claude --resume",
            " 21     1 node /opt/homebrew/bin/codex exec",
            " 22     1 node --no-warnings --test dist/test/a.test.js",
            " 23     1 node server.js",
            " 24     1 /Applications/Claude.app/Contents/MacOS/Claude",
        ]
        .join("\n");
        let pids: Vec<u32> = other_activity(&ps, 12).iter().map(|x| x.split(' ').next().unwrap().parse().unwrap()).collect();
        assert_eq!(pids, [20, 21, 22]);
        assert_eq!(busy_reason(0.5, 4.0, &[]), None);
        assert!(busy_reason(5.0, 4.0, &[]).unwrap().contains("load average 5.00 is above --max-load 4"));
        assert!(Regex::new(r"other agents or test runs are active:\n\s+20 claude").unwrap().is_match(&busy_reason(0.5, 4.0, &["20 claude".into()]).unwrap()));
    }

    fn fake_result(agent: &str, condition: &str, seed: i64, correct: f64, broken: f64, makespan_s: Option<f64>, cost: Option<f64>) -> Value {
        json!({"agent": agent, "condition": condition, "seed": seed, "model": if agent == "codex" { "gpt" } else { "haiku" },
               "metrics": {"correct": correct, "broken": broken, "makespanMs": makespan_s.map(|s| s * 1000.0), "costUsd": cost},
               "agentRuns": [], "agentStarts": [], "landings": []})
    }

    // TS: 'seeds are paired: the spread over seeds and the paired differences against each control'
    #[test]
    fn seeds_are_paired() {
        let rs = vec![
            fake_result("claude", "none", 1, 10.0, 2.0, Some(300.0), Some(1.0)),
            fake_result("claude", "none", 2, 8.0, 3.0, Some(400.0), Some(1.2)),
            fake_result("claude", "none", 3, 9.0, 1.0, Some(350.0), Some(1.1)),
            fake_result("claude", "none+ci", 1, 11.0, 0.0, Some(500.0), Some(1.5)),
            fake_result("claude", "none+ci", 2, 10.0, 0.0, Some(450.0), Some(1.4)),
            fake_result("claude", "none+ci", 3, 11.0, 0.0, Some(480.0), None),
            fake_result("claude", "check", 1, 12.0, 0.0, Some(280.0), Some(1.3)),
            fake_result("claude", "check", 1, 10.0, 0.0, Some(320.0), Some(1.1)),
            fake_result("claude", "check", 2, 11.0, 0.0, Some(390.0), Some(1.2)),
            fake_result("claude", "check", 3, 12.0, 0.0, Some(300.0), Some(1.0)),
        ];
        let sp = report::spread(&rs);
        let get = |c: &str, k: &str| sp.iter().find(|(x, _)| x == c).unwrap().1.iter().find(|(m, _)| *m == k).unwrap().1;
        let s = get("check", "correct");
        assert_eq!((s.seeds, s.median, s.min, s.max), (3, Some(11.0), Some(11.0), Some(12.0)));
        let s = get("check", "makespanS");
        assert_eq!((s.seeds, s.median, s.min, s.max), (3, Some(300.0), Some(300.0), Some(390.0)));
        let cost = get("none+ci", "costUsd");
        assert_eq!((cost.seeds, cost.min, cost.max), (3, Some(1.4), Some(1.5)));
        assert!((cost.median.unwrap() - 1.45).abs() < 1e-9);
        let d = report::paired_diffs(&rs);
        let keys: Vec<(String, String, Option<i64>)> = d.iter().map(|x| (x.condition.clone(), x.vs.clone(), x.seed)).collect();
        let want: Vec<(String, String, Option<i64>)> = ["none", "none+ci"]
            .iter()
            .flat_map(|vs| [Some(1), Some(2), Some(3), None].into_iter().map(move |s| ("check".to_string(), vs.to_string(), s)))
            .collect();
        assert_eq!(keys, want);
        let at = |vs: &str, seed: Option<i64>, k: &str| d.iter().find(|x| x.vs == vs && x.seed == seed).unwrap().diff.iter().find(|(m, _)| *m == k).unwrap().1;
        let near = |a: Option<f64>, b: f64| assert!(a.is_some_and(|a| (a - b).abs() < 1e-9), "{a:?} != {b}");
        near(at("none", Some(1), "correct"), 1.0);
        near(at("none", Some(1), "costUsd"), 0.2);
        near(at("none", Some(2), "makespanS"), -10.0);
        near(at("none", Some(3), "makespanS"), -50.0);
        assert_eq!(at("none", None, "correct"), Some(3.0));
        assert_eq!(at("none", None, "broken"), Some(-2.0));
        assert_eq!(at("none+ci", Some(3), "costUsd"), None, "unknown cost: no difference");
        assert_eq!(at("none+ci", None, "makespanS"), Some(-180.0));
        near(at("none+ci", None, "costUsd"), -0.25);
        // Merged results of both agents: each agent has its own tables.
        let mut all = rs.clone();
        all.push(fake_result("codex", "none", 1, 5.0, 0.0, Some(100.0), None));
        all.push(fake_result("codex", "check", 1, 6.0, 0.0, Some(90.0), None));
        let md = report::to_markdown(&all, &[]);
        let sections: Vec<&str> = md.split("\n## ").skip(1).collect();
        assert_eq!(sections.len(), 2);
        assert!(sections[0].starts_with("Agent claude, model haiku") && sections[1].starts_with("Agent codex, model gpt"));
        assert!(sections[0].contains("### Paired differences against none") && sections[0].contains("| check | 3 |"));
        assert!(sections[1].contains("| check | 1 |") && !sections[1].contains("| none+ci"));
    }

    // TS: 'adaptsTo: the edit that calls the helper the landed way'
    #[test]
    fn adapts_to_the_landed_way() {
        assert!(adapts_to("h0", Change::Param, false, "return h0.h0(x, 1) * 2"));
        assert!(!adapts_to("h0", Change::Param, false, "return h0.h0(x) * 2"));
        assert!(adapts_to("h1", Change::Rename, false, "h1.h1_v2(x)"));
        assert!(adapts_to("h1", Change::Rename, true, "h1.h1_v3(x)"));
        assert!(!adapts_to("h1", Change::Rename, true, "h1.h1_v2(x)"));
        assert!(adapts_to("h2", Change::Return, false, "h2.h2(x)[0] * 2"));
        assert!(adapts_to("h2", Change::Return, true, "h2.h2(x)[\"value\"]"));
    }

    // TS: 'the sync report names what was in progress when a sync was skipped'
    #[test]
    fn the_sync_report_names_what_was_in_progress() {
        assert_eq!(report::skip_key("in_progress_op", Some("another tool call is running in this workspace")), "in_progress_op (another tool call is running)");
        assert_eq!(report::skip_key("in_progress_op", Some("a merge is in progress")), "in_progress_op (a merge is in progress)");
        assert_eq!(report::skip_key("not_relevant", None), "not_relevant");
        let run = |skipped: Value| json!({"condition": "warn+sync", "sync": {"auto": 0, "skipped": skipped}});
        let rows = report::sync_rows(&[run(json!({"in_progress_op (another tool call is running)": 2, "not_relevant": 1})), run(json!({"in_progress_op (another tool call is running)": 1}))]);
        assert_eq!(
            Value::Object(rows[0].clone()),
            json!({"condition": "warn+sync", "runs": 2, "syncs": 0, "skipped": 4, "skippedBy": "in_progress_op (another tool call is running) 3, not_relevant 1"})
        );
    }

    #[test]
    fn prompts_and_notes() {
        assert_eq!(callers_note("write_skew", "pkg/m1.py calls h1 (not landed yet) the old way", "h1"), Some("warning"));
        assert_eq!(callers_note("write_skew", "main has a call of h1 that your change breaks", "h1"), Some("landed"));
        assert_eq!(callers_note("refresh", "mascc merged main: t0 added calls of it that use the old form", "h1"), None);
        assert_eq!(wait_source("you saw it with mascc diff --uncommitted and in a warning"), Some("both"));
        assert_eq!(wait_source("shown in a warning"), Some("warning"));
        assert_eq!(wait_source("other"), None);
        assert_eq!(write_text(Some(r#"{"new_string":"a","edits":[{"new_string":"b"}]}"#), Some("c")), "a\nb\nc");
        assert_eq!(transcript_prefix("warn", 2, 1, 2, Some((120.0, 0.5)), None), "warn-seed2-rep2-tests120-cov0.5");
        assert_eq!(transcript_prefix("warn", 2, 0, 1, Some((0.0, 1.0)), Some(0.1)), "warn-seed2-tests0-cov1-delay0.1");
        assert_eq!(delay_env(None), Vec::<(String, String)>::new());
        assert_eq!(delay_env(Some(0.0)), Vec::<(String, String)>::new());
        assert_eq!(delay_env(Some(2.5)), vec![("MASCC_TEST_NEWS_DELAY_MS".to_string(), "2500".to_string())]);
    }
}
