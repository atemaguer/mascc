//! Simulated agents for deterministic replay (Experiment A): no LLM. Each task runs in its own git
//! workspace (its snapshot) and every step goes through the real `mascc hook` (a mascc executable, run as a process) with
//! Claude Code's payload shapes. Steps of concurrent tasks interleave on a seeded schedule; agents react to notices and
//! denies by a reaction model; finished tasks are committed and integrated as the condition prescribes, and the hidden
//! oracle is evaluated on main after every integration.
//!
//! Long-lived mode (`lifetime`): each agent keeps one workspace and branch for the whole run and does several tasks on
//! it, a new session every few tasks, committing after each task, optionally rebasing onto main before each, and
//! landing every few tasks.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::prng::Prng;
use crate::text::{self, script};
use crate::workload::{generate, Change, LongParams, Pair, Task, TaskKind, Uses, Variant, WorkloadParams};
use mascc_conformance::record::{shim_argv, TraceRecorder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaction {
    Ignore,
    Reread,
    Adapt,
}

impl Reaction {
    pub fn parse(s: &str) -> Option<Reaction> {
        match s {
            "ignore" => Some(Reaction::Ignore),
            "reread" => Some(Reaction::Reread),
            "adapt" => Some(Reaction::Adapt),
            _ => None,
        }
    }
}

/// How a task whose integration failed is recovered: `redo` (start over from main), `rebase` (keep the work, rebase,
/// integrate again), `repair` (rebase resolving add/add conflicts, fix the uses of the functions the rejection names).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Recovery {
    #[default]
    Redo,
    Rebase,
    Repair,
}

pub const RECOVERIES: [&str; 3] = ["redo", "rebase", "repair"];
pub const MAX_RECOVERIES: u32 = 2;

impl Recovery {
    pub fn parse(s: &str) -> Option<Recovery> {
        match s {
            "redo" => Some(Recovery::Redo),
            "rebase" => Some(Recovery::Rebase),
            "repair" => Some(Recovery::Repair),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Recovery::Redo => "redo",
            Recovery::Rebase => "rebase",
            Recovery::Repair => "repair",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecoveryRec {
    pub task: usize,
    pub strategy: Recovery,
    /// A rebase/repair that couldn't be applied and fell back to a redo (both are charged).
    pub degraded: bool,
    /// Share of an in-place recovery charged to this task: 1/n when one rebase or repair covers a batch of n tasks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<f64>,
}

/// One boundary policy's view of the recorded history (`mascc history --compare`, range granularity).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BoundaryStats {
    pub policy: String,
    pub transactions: f64,
    #[serde(rename = "callsPerTxn")]
    pub calls_per_txn: f64,
    #[serde(rename = "G0")]
    pub g0: f64,
    #[serde(rename = "G1c")]
    pub g1c: f64,
    #[serde(rename = "G-single")]
    pub g_single: f64,
    #[serde(rename = "G2")]
    pub g2: f64,
    pub verdict: String,
    #[serde(rename = "dirtyReads", default, skip_serializing_if = "Option::is_none")]
    pub dirty_reads: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Boundaries {
    pub attempted: Vec<BoundaryStats>,
    pub committed: Vec<BoundaryStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_per_read: Option<Vec<BoundaryStats>>,
}

#[derive(Debug, Clone)]
pub struct Condition {
    pub name: String,
    /// Live notices from the hook.
    pub notify: bool,
    /// Integrate through `mascc land` with validation.
    pub si_gate: bool,
    /// Run the test suite as a gate check before landing (a CI merge queue).
    pub ci_checks: bool,
    /// Deny-lease the hottest module.
    pub leases: bool,
    /// mascc diff --uncommitted (live only).
    pub uncommitted: bool,
    /// automation.sync (live only); None: `advise`.
    pub sync: Option<String>,
}

/// The conditions, in the order of the TypeScript CONDITIONS object.
pub fn conditions() -> Vec<Condition> {
    let c = |name: &str, notify, si_gate, ci_checks, leases| Condition { name: name.into(), notify, si_gate, ci_checks, leases, uncommitted: false, sync: None };
    vec![
        c("baseline", false, false, false, false),
        c("warn", true, false, false, false),
        c("check", false, true, false, false),
        c("ci", false, false, true, false),
        c("warn+check", true, true, false, false),
        c("leases", false, true, false, true),
    ]
}

pub fn condition(name: &str) -> Option<Condition> {
    conditions().into_iter().find(|c| c.name == name)
}

/// `warn+sync`: warn+check, and mascc merges main into a workspace itself when a landing concerns it
/// (`automation.sync: auto`). Not in the default list; `--conditions warn+sync` (sim and live).
pub fn warn_sync() -> Condition {
    Condition { sync: Some("auto".into()), ..conditions().into_iter().find(|c| c.name == "warn+check").expect("warn+check") }.named("warn+sync")
}

impl Condition {
    fn named(mut self, name: &str) -> Condition {
        self.name = name.into();
        self
    }
}

/// Long-lived agents: one workspace and branch per agent for the whole run.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Lifetime {
    /// Tasks an agent finishes between landings.
    pub land_every: usize,
    /// Tasks per agent session.
    pub session_every: usize,
    /// Rebase onto main before each task.
    pub sync: bool,
}

pub const DEFAULT_LIFETIME: Lifetime = Lifetime { land_every: 2, session_every: 3, sync: true };

/// Contention management settings: `off`, `stall`, `stall+reserve`.
pub const CONTENTIONS: [&str; 3] = ["off", "stall", "stall+reserve"];

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub workload: WorkloadParams,
    pub lifetime: Option<Lifetime>,
    /// landing.reads: snapshot (default), read-committed, read-set.
    pub reads: Option<String>,
    /// landing.contention: off (default), stall, stall+reserve.
    pub contention: Option<String>,
    /// landing.scope: whole (default), selective, maximal.
    pub landing: Option<String>,
    /// Run the read-version checker (slow).
    pub read_version: bool,
    pub condition: Condition,
    pub agents: usize,
    pub reaction: Reaction,
    pub recovery: Option<Recovery>,
    pub max_recoveries: Option<u32>,
    pub keep: bool,
    /// Record a golden trace into this directory.
    pub trace: Option<PathBuf>,
    /// The mascc executable every mascc call runs. Default: this checkout's target/release/mascc.
    pub bin: Option<PathBuf>,
    /// `--delay`: hold back what an agent learns about other agents by this many seconds (mascc's test-only
    /// MASCC_TEST_NEWS_DELAY_MS, on every mascc call and hook of the run). None: not set, as before `--delay` existed.
    pub delay_s: Option<f64>,
    /// The simulated clock (with `delay_s`, sim only): every scripted tool call of an agent takes `call_seconds`, so
    /// the run's clock (`MASCC_NOW`) advances `call_seconds / agents` per step. None: the wall clock.
    pub call_seconds: Option<f64>,
    /// `--workspaces`: the kind of workspace the agents work in.
    pub workspaces: Workspaces,
    /// `--relevance`: the policy's `warn.relevance` (None: the policy does not set it, so mascc's default applies).
    pub relevance: Option<String>,
    /// `--workload long|text|mixed`: a workload of features and disruptors (text.rs) and its sizes, instead of the
    /// default workload.
    pub variant: Option<(Variant, LongParams)>,
    /// `--refused`: the agents' events have Claude Code's shape (each call is a batch of one, ended by a PostToolBatch),
    /// and each agent's first step is a shell command Claude Code refuses after its hooks ran (its permission check:
    /// PreToolUse, then only the batch's PostToolBatch lists it; no PostToolUse).
    pub refused: bool,
}

/// `--workspaces worktree|clone|mixed|sandbox`: the agents' workspaces are git worktrees (`git worktree add`, as
/// before), clones of the run's shared remote (`mascc workspace new --kind clone`), or both, alternating (the first
/// agent's a clone), or sandboxes behind one gateway (`mascc workspace new --kind sandbox`, crate::sandboxes). A
/// condition without mascc (no store) can't have clones: its agents work in worktrees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Workspaces {
    #[default]
    Worktree,
    Clone,
    Mixed,
    Sandbox,
}

impl Workspaces {
    pub fn parse(s: &str) -> Option<Workspaces> {
        match s {
            "worktree" | "worktrees" | "git-worktree" => Some(Workspaces::Worktree),
            "clone" | "clones" => Some(Workspaces::Clone),
            "mixed" => Some(Workspaces::Mixed),
            "sandbox" | "sandboxes" => Some(Workspaces::Sandbox),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Workspaces::Worktree => "worktree",
            Workspaces::Clone => "clone",
            Workspaces::Mixed => "mixed",
            Workspaces::Sandbox => "sandbox",
        }
    }

    /// Whether the `n`-th workspace of a run (from 0) is a clone.
    pub fn nth_is_clone(self, n: usize) -> bool {
        match self {
            Workspaces::Worktree => false,
            Workspaces::Clone | Workspaces::Sandbox => true,
            Workspaces::Mixed => n.is_multiple_of(2),
        }
    }
}

/// Where the simulated clock starts (epoch ms).
pub const SIM_CLOCK_START_MS: f64 = 1_800_000_000_000.0;

impl RunConfig {
    pub fn new(workload: WorkloadParams, condition: Condition, agents: usize, reaction: Reaction) -> RunConfig {
        RunConfig {
            workload,
            lifetime: None,
            reads: None,
            contention: None,
            landing: None,
            read_version: false,
            condition,
            agents,
            reaction,
            recovery: None,
            max_recoveries: None,
            keep: false,
            trace: None,
            bin: None,
            delay_s: None,
            call_seconds: None,
            workspaces: Workspaces::Worktree,
            relevance: None,
            variant: None,
            refused: false,
        }
    }
}

/// One run's result: runs.json has these, with the TypeScript bench's names and order.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct RunResult {
    pub condition: String,
    pub recovery: Recovery,
    pub seed: f64,
    pub skew: f64,
    pub tasks: usize,
    pub agents: usize,
    pub integrated: u64,
    pub broken: u64,
    pub broken_passed_visible: u64,
    pub test_seconds: f64,
    pub coverage: f64,
    pub correct: u64,
    pub conflicts: u64,
    pub rejections: u64,
    pub rejected: u64,
    pub subsumed: u64,
    pub retries: u64,
    pub recoveries: Vec<RecoveryRec>,
    pub log: Vec<String>,
    pub notices_delivered: u64,
    pub denies: u64,
    pub hook_calls: u64,
    pub hook_ms: f64,
    pub integration_ms: f64,
    pub wall_ms: f64,
    pub useful_per_sec: f64,
    pub final_green: bool,
    pub attempted_verdict: Option<String>,
    pub committed_verdict: Option<String>,
    pub mode: String,
    pub lifetime: Option<Lifetime>,
    pub landings: u64,
    pub syncs: u64,
    pub sync_conflicts: u64,
    pub boundaries: Option<Boundaries>,
    pub reads: String,
    pub committed_verdict_read_committed: Option<String>,
    pub dirty_reads: f64,
    pub committed_verdict_read_set: Option<String>,
    pub read_version_violations: u64,
    pub read_version_violations_checkpoint: u64,
    pub broken_checked: u64,
    pub broken_flagged: u64,
    pub contention: String,
    pub landing: String,
    pub partials: u64,
    pub kept_by_partial: u64,
    pub steps: u64,
    pub deferrals: u64,
    pub stall_steps: u64,
    pub wait_breaks: u64,
    pub slot_borrows: u64,
    pub reservations: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// `--delay` in seconds (absent: not set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_s: Option<f64>,
    /// `--workspaces`: the kind of the agents' workspaces (`worktree`, `clone`, `mixed`; absent in runs saved before it
    /// existed: worktrees).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<String>,
    /// With `--delay`: seconds of simulated time per tool call of one agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_seconds: Option<f64>,
    /// With `--delay`: for each caller task that a warning told its target's new signature, simulated seconds from the
    /// signature change to that warning (time to awareness).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aware_s: Option<Vec<f64>>,
    /// With `--delay`: integration attempts of caller tasks whose call followed a signature a warning announced (the
    /// agent adapted before integrating).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapted: Option<u64>,
    /// With `--delay`: integration attempts of caller tasks whose target's signature changed on main (or in a peer's
    /// work) before they integrated: the pairs that could adapt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposed: Option<u64>,
    /// With `--delay`: simulated seconds from the start until the last correct integration, when every task ended
    /// correct (else None).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until_all_correct_s: Option<f64>,
    /// `--relevance`: the policy's warn.relevance (absent: not set, mascc's default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relevance: Option<String>,
    /// `--workload long|text|mixed` (absent: the default workload) and its sizes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long: Option<Value>,
    /// The warnings each task's agent was given (the `- [` items of the hooks' additional context) and their text's
    /// length in characters (the whole context the agent read), by task id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings_by_task: Option<std::collections::BTreeMap<String, u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_chars_by_task: Option<std::collections::BTreeMap<String, u64>>,
    /// The known pairs of a workload of features and disruptors, with what the feature's agent learned and did (see
    /// `PairRec`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairs: Option<Vec<PairRec>>,
    /// Landing-check rejections probed after the fact (the branch merged onto main as it was, the oracle run), and
    /// how many would have passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejections_probed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejections_would_pass: Option<u64>,
    /// Under `automation.sync: auto` (warn+sync): the merges mascc recorded (`auto`) and the syncs it judged and
    /// skipped, by reason (`skipped`), as in the live bench's runs.json.
    #[serde(rename = "sync", skip_serializing_if = "Option::is_none")]
    pub mascc_sync: Option<Value>,
}

/// A known pair in a sim run: the disruptor changes what the feature task uses.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PairRec {
    pub disruptor: usize,
    pub feature: usize,
    pub target: String,
    pub change: String,
    pub revised: bool,
    /// At the feature's first integration attempt: had the disruptor's change landed (`disruptor-first`) or not
    /// (`feature-first`)? None: the feature never integrated.
    pub order: Option<String>,
    /// A warning that names the target reached the feature's agent.
    pub told: bool,
    /// The agent rewrote its references after a warning (it brought main in and read the target again).
    pub rechecked: bool,
    /// Disruptor-first: the feature's first integration attempt landed and main stayed correct (it had adapted).
    pub adapted: Option<bool>,
    /// With the simulated clock (`--delay`): seconds from the disruptor's first change to the warning that told it.
    pub aware_s: Option<f64>,
}

impl RunResult {
    /// The result as the TypeScript bench writes it in runs.json.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("a run result is JSON")
    }
}

const GIT_ENV: [(&str, &str); 4] =
    [("GIT_AUTHOR_NAME", "bench"), ("GIT_AUTHOR_EMAIL", "bench@example.com"), ("GIT_COMMITTER_NAME", "bench"), ("GIT_COMMITTER_EMAIL", "bench@example.com")];

/// In a clone (`--workspaces clone`), a git command that names main fetches it first: the scripted agent fetches
/// before it rebases onto main or compares with it, as an agent in a clone would.
fn fetch_main_first(cwd: &Path, args: &[&str]) {
    let names_main = args.iter().any(|a| *a == "main" || a.starts_with("main..") || a.starts_with("main:") || a.ends_with("..main") || a.contains("..main"));
    let Some(config) = std::fs::read_to_string(cwd.join(".git/config")).ok().filter(|c| c.contains("[mascc]") && cwd.join(".git").is_dir()) else { return };
    if !names_main {
        return;
    }
    // The main checkout's own commits on main (a plain-git integration) reach the remote first, as a person pushes them.
    let value = |key: &str| config.lines().map(str::trim).find_map(|l| l.strip_prefix(key).map(|v| v.trim_start_matches([' ', '=']).trim().trim_matches('"').to_string()));
    if let (Some(coord), Some(remote)) = (value("coordinator"), value("url")) {
        let _ = Command::new("git").args(["push", "-q", "--no-verify", &remote, "refs/heads/main:refs/heads/main"]).current_dir(coord).envs(GIT_ENV).stdin(Stdio::null()).output();
    }
    let _ = Command::new("git").args(["fetch", "-q", "--no-tags", "origin", "+refs/heads/main:refs/heads/main"]).current_dir(cwd).envs(GIT_ENV).envs(crate::sandboxes::git_path()).stdin(Stdio::null()).output();
}

/// `git` in `cwd`, its stdout trimmed; panics if it fails (as the TypeScript bench throws).
pub fn git(cwd: &Path, args: &[&str]) -> String {
    fetch_main_first(cwd, args);
    let out = Command::new("git").args(args).current_dir(cwd).envs(GIT_ENV).envs(crate::sandboxes::git_path()).stdin(Stdio::null()).output().expect("git runs");
    if !out.status.success() {
        panic!("git {} (in {}) failed: {}", args.join(" "), cwd.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The commit `rev` names in the repository at `cwd` (None: no such revision).
pub fn git_maybe_rev(cwd: &Path, rev: &str) -> Option<String> {
    let out = Command::new("git").args(["rev-parse", "-q", "--verify", &format!("{rev}^{{commit}}")]).current_dir(cwd).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git` in `cwd`: did it succeed?
pub fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    fetch_main_first(cwd, args);
    Command::new("git").args(args).current_dir(cwd).envs(GIT_ENV).envs(crate::sandboxes::git_path()).stdin(Stdio::null()).output().map(|o| o.status.success()).unwrap_or(false)
}

/// The visible suite in `cwd` (run_tests.py, as the agents run it).
pub fn tests_pass(cwd: &Path) -> bool {
    Command::new("python3")
        .arg("run_tests.py")
        .current_dir(cwd)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// A harness script on the repository `cwd`: whether it passed, and the end of its output.
fn harness_run(script: &Path, cwd: &Path) -> (bool, String) {
    let out = Command::new("python3").arg(script).arg(cwd).current_dir(cwd).env("PYTHONDONTWRITEBYTECODE", "1").output().expect("python3 runs");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let lines: Vec<&str> = text.trim().split('\n').collect();
    (out.status.success(), lines[lines.len().saturating_sub(20)..].join("\n"))
}

/// A mascc process's outcome.
#[derive(Debug, Clone)]
pub struct CliOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Default)]
pub struct HookOut {
    pub context: Option<String>,
    pub decision: Option<String>,
}

/// The default mascc executable: this checkout's target/release/mascc.
pub fn default_bin() -> PathBuf {
    mascc_conformance::checkout().join("target/release/mascc")
}

fn ms_since(t0: Instant) -> f64 {
    t0.elapsed().as_secs_f64() * 1000.0
}

/// One run: its directory (main, the workspaces, MASCC_HOME, the oracle), the schedule's randomness, and the result.
pub struct Run {
    pub cfg: RunConfig,
    pub root: PathBuf,
    pub main: PathBuf,
    /// MASCC_HOME for every mascc process of the run.
    pub home: PathBuf,
    /// The harness's own files, outside every repository and workspace.
    pub harness_dir: PathBuf,
    pub rand: Prng,
    pub res: RunResult,
    tool_seq: u64,
    measure_ms: f64,
    /// Bumped whenever main moves or a transaction ends: what a deferred landing waits for.
    pub land_epoch: u64,
    /// With cfg.trace: the recorder every mascc call goes through.
    pub recorder: Option<TraceRecorder>,
    /// The mascc executable (absolute).
    pub bin: PathBuf,
    /// With `--delay`: when each function's signature was last changed by a task (simulated ms), for time to awareness.
    pub sig_at: HashMap<String, f64>,
    /// How many agent workspaces the run made (`--workspaces mixed` alternates by it).
    pub made: usize,
    /// `--workspaces sandbox`: the run's coordinator and gateway.
    pub gateways: Option<std::sync::Mutex<crate::sandboxes::Gateways>>,
    /// `--workspaces sandbox`: each sandbox's workspace directory and its processes' environment.
    pub sandbox_env: std::sync::Mutex<Vec<(PathBuf, crate::sandboxes::Env)>>,
    /// A workload of features and disruptors: its known pairs, when each disruptor first changed its target (simulated
    /// seconds, or 0 on the wall clock), the tasks that landed correctly, and those that made an integration attempt.
    pub pairs: Vec<Pair>,
    pub changed_at: HashMap<String, f64>,
    pub landed: HashSet<usize>,
    pub integrated_once: HashSet<usize>,
    /// The branch the agents' work lands on (`main`; a person's feature branch in `--workload branches`).
    pub target: String,
    /// `--workload branches`: where the changes of other branches reach this person's clone once they are on main
    /// (`origin/main`, after a fetch). None: one level only.
    pub outer_main: Option<String>,
    /// Appended to the agents' branch names (`--workload branches`: `-fix<n>` for an outer repair's agents).
    pub branch_suffix: String,
    /// `--workload branches`: the targets another person's branch changes. An agent told about one does not wait for
    /// it to land (it reaches main only with that whole branch); it brings main in once the change is there.
    pub foreign: HashSet<String>,
}

impl Run {
    pub fn new(cfg: RunConfig) -> Run {
        let tmp = tempfile::Builder::new().prefix(&format!("mascc-bench-{}-", cfg.condition.name)).tempdir().expect("a temp dir").keep();
        let root = fs::canonicalize(&tmp).expect("realpath");
        let main = root.join("main");
        let home = root.join("mascc-home");
        let harness_dir = root.join("oracle");
        let rand = Prng::new(cfg.workload.seed * 31.0 + 7.0);
        let bin = mascc_stig_core::home::resolve(&cfg.bin.clone().unwrap_or_else(default_bin));
        let recorder = cfg.trace.as_ref().map(|_| TraceRecorder::new(&root, shim_argv()).target(vec![bin.to_string_lossy().into_owned()]));
        let w = &cfg.workload;
        let res = RunResult {
            condition: cfg.condition.name.clone(),
            recovery: cfg.recovery.unwrap_or_default(),
            seed: w.seed,
            skew: w.skew,
            tasks: w.tasks,
            agents: cfg.agents,
            test_seconds: w.test_seconds.unwrap_or(0.0),
            coverage: w.coverage.unwrap_or(1.0),
            mode: if cfg.lifetime.is_some() { "long-lived" } else { "per-task" }.into(),
            lifetime: cfg.lifetime.clone(),
            reads: cfg.reads.clone().unwrap_or_else(|| "snapshot".into()),
            contention: cfg.contention.clone().unwrap_or_else(|| "off".into()),
            landing: cfg.landing.clone().unwrap_or_else(|| "whole".into()),
            ..RunResult::default()
        };
        let mut res = res;
        if cfg.delay_s.is_some() {
            res.delay_s = cfg.delay_s;
            res.call_seconds = cfg.call_seconds;
            res.aware_s = Some(Vec::new());
            res.adapted = Some(0);
            res.exposed = Some(0);
        }
        res.workspaces = Some(cfg.workspaces.as_str().to_string());
        res.relevance = cfg.relevance.clone();
        if let Some((v, l)) = &cfg.variant {
            res.workload = Some(v.as_str().to_string());
            res.long = Some(json!({"features": l.features, "featureModules": l.feature_modules, "disruptors": l.disruptors, "revise": l.revise}));
            res.warnings_by_task = Some(Default::default());
            res.warning_chars_by_task = Some(Default::default());
            res.rejections_probed = Some(0);
            res.rejections_would_pass = Some(0);
        }
        Run { cfg, root, main, home, harness_dir, rand, res, tool_seq: 0, measure_ms: 0.0, land_epoch: 0, recorder, bin, sig_at: HashMap::new(), made: 0, gateways: None, sandbox_env: std::sync::Mutex::new(Vec::new()), pairs: Vec::new(), changed_at: HashMap::new(), landed: HashSet::new(), integrated_once: HashSet::new(), target: "main".into(), outer_main: None, branch_suffix: String::new(), foreign: HashSet::new() }
    }

    /// The repository, the harness's files, and (unless `mascc` is false) mascc's store and the condition's policy.
    pub fn setup(&mut self, files: &[(String, String)], harness: &[(String, String)], mascc: bool) {
        fs::create_dir(&self.harness_dir).expect("mkdir oracle");
        for (rel, content) in harness {
            fs::write(self.harness_dir.join(rel), content).expect("write harness");
        }
        fs::create_dir(&self.main).expect("mkdir main");
        for (rel, content) in files {
            let p = self.main.join(rel);
            fs::create_dir_all(p.parent().expect("a parent")).expect("mkdir");
            fs::write(p, content).expect("write");
        }
        git(&self.main, &["init", "-q", "-b", "main"]);
        git(&self.main, &["add", "-A"]);
        git(&self.main, &["commit", "-q", "-m", "init"]);
        if mascc {
            self.setup_store();
        }
    }

    /// `--workload branches`: this person's clone of the shared remote, on its own feature branch (pushed), the
    /// harness's files, and mascc's store (its own state directory) and the condition's policy. The agents' work lands
    /// on the branch.
    pub fn setup_person(&mut self, remote: &Path, branch: &str, harness: &[(String, String)]) {
        fs::create_dir(&self.harness_dir).expect("mkdir oracle");
        for (rel, content) in harness {
            fs::write(self.harness_dir.join(rel), content).expect("write harness");
        }
        let root = self.root.clone();
        git(&root, &["clone", "-q", &remote.to_string_lossy(), &self.main.to_string_lossy()]);
        git(&self.main, &["checkout", "-q", "-b", branch]);
        git(&self.main, &["push", "-q", "-u", "origin", branch]);
        self.target = branch.to_string();
        self.outer_main = Some("origin/main".into());
        self.setup_store();
    }

    /// mascc's store for the repository at `self.main`, and the condition's policy.
    fn setup_store(&mut self) {
        let main = self.main.clone();
        self.cli(&["setup", "--no-hooks"], &main);
        let c = &self.cfg.condition;
        let contention = self.cfg.contention.as_deref().unwrap_or("off");
        let mut landing = json!({
            "validate": c.si_gate, "checks": if c.ci_checks { vec!["python3 run_tests.py"] } else { vec![] }, "warn": c.notify, "accumulate": false,
            "reads": self.cfg.reads.as_deref().unwrap_or("snapshot"),
            "contention": { "starvation_after": if contention == "stall+reserve" { 2 } else { 0 }, "max_wait": "10m", "reservation_grace": "1m" },
            "scope": self.cfg.landing.as_deref().unwrap_or("whole"),
        });
        let ts = self.cfg.workload.test_seconds.unwrap_or(0.0);
        if ts > 480.0 {
            landing["timeout"] = Value::from(format!("{}s", (ts * 1.25 + 60.0).ceil()));
        }
        let policy = json!({
            "version": 1,
            "warn": warn_policy(c, self.cfg.relevance.as_deref()),
            "default_action": if c.notify { "warn" } else { "record" },
            "rules": { "dirty_read": ["error", { "contention": if contention == "off" { "reject" } else { "stall" } }] },
            "landing": landing,
            "path_rules": if c.leases { json!([{ "paths": ["pkg/m0.py"], "on_conflict": "deny", "lease_ttl": "10m" }]) } else { json!([]) },
            "automation": { "boundaries": "manual", "landing": "manual", "sync": c.sync.as_deref().unwrap_or("advise") },
        });
        fs::write(self.state_dir().join("policy.json"), mascc_stig_core::json::pretty(&policy)).expect("write policy");
        if self.cfg.workspaces == Workspaces::Sandbox {
            let run = &*self;
            let cli = |args: &[&str], cwd: &Path| {
                let o = run.cli(args, cwd);
                (o.code, o.stdout, o.stderr)
            };
            let g = crate::sandboxes::Gateways::start(&self.bin, &self.main, &self.home, &self.root, self.cfg.agents, &cli).unwrap_or_else(|e| panic!("--workspaces sandbox: {e}"));
            self.gateways = Some(std::sync::Mutex::new(g));
        }
    }

    /// `--relevance`: does the mascc under test accept the policy the run wrote (its `warn.relevance` mode)? An
    /// unknown mode fails here, before any agent starts, with mascc's own message.
    pub fn check_policy(&self) -> Result<(), String> {
        let Some(mode) = self.cfg.relevance.as_deref() else {
            return Ok(());
        };
        let r = self.cli(&["policy", "validate"], &self.main);
        if r.code == 0 {
            return Ok(());
        }
        let why = format!("{}{}", r.stdout.trim(), r.stderr.trim());
        let why = why
            .rsplit(": warn.relevance")
            .next()
            .map(|w| format!("warn.relevance{w}"))
            .unwrap_or(why.clone());
        Err(format!(
            "--relevance {mode}: the mascc under test ({}) does not accept this mode: {why}",
            self.bin.display()
        ))
    }

    /// The environment of the processes of the sandbox whose workspace contains `cwd` (None: not in a sandbox).
    pub fn sandbox_env_at(&self, cwd: &Path) -> Option<Vec<(String, String)>> {
        self.sandbox_env.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(wt, _)| cwd.starts_with(wt)).map(|(_, e)| e.clone())
    }

    /// Main moved back to `to` (a broken landing reverted, as after post-merge CI). The shared remote that clones
    /// and sandboxes take main from is set back too: else their next workspaces would start from the broken commit.
    pub fn revert_main(&self, to: &str) {
        git(&self.main, &["reset", "-q", "--hard", to]);
        let clones = self.state_dir().join("remote.git");
        let remote = self.sandbox_remote().or_else(|| clones.exists().then(|| clones.to_string_lossy().into_owned()));
        if let Some(r) = remote {
            git_ok(&self.main, &["push", "-q", "--force", "--no-verify", &r, "refs/heads/main:refs/heads/main"]);
        }
    }

    /// The shared remote of a run with sandboxes (None: it has none).
    pub fn sandbox_remote(&self) -> Option<String> {
        self.gateways.as_ref().map(|g| g.lock().unwrap_or_else(|e| e.into_inner()).remote().to_string())
    }

    /// A sandbox's workspace at `wt` is gone: its processes' environment is forgotten.
    pub fn forget_sandbox(&self, wt: &Path) {
        self.sandbox_env.lock().unwrap_or_else(|e| e.into_inner()).retain(|(w, _)| !w.starts_with(wt) && !wt.starts_with(w));
    }

    /// `--workspaces sandbox`: make the `n`-th agent's workspace, a sandbox behind the run's gateway, at `wt` on
    /// `branch`. Its workspace id.
    pub fn new_sandbox(&self, n: usize, branch: &str, wt: &Path) -> Result<String, String> {
        let (sock, env) = {
            let mut g = self.gateways.as_ref().ok_or("the run has no gateway")?.lock().unwrap_or_else(|e| e.into_inner());
            (g.socket(n)?, g.env(n))
        };
        let main = self.main.clone();
        let w = wt.to_string_lossy().into_owned();
        let mut c = self.mascc_command();
        c.args(["workspace", "new", "--kind", "sandbox", branch, "--gateway"]).arg(&sock).args(["--branch", branch, "--dir", &w, "--agent", "none", "--json"]);
        c.current_dir(&main).envs(GIT_ENV).env("MASCC_DAEMON", "off").env("MASCC_TEST_TIERS", crate::tiers_env()).envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str()))).stdin(Stdio::null());
        let out = c.output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!("mascc workspace new --kind sandbox {branch}: {}", String::from_utf8_lossy(&out.stderr)));
        }
        let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("workspace new --json: {e}"))?;
        let root = PathBuf::from(v["path"].as_str().unwrap_or(&w));
        self.sandbox_env.lock().unwrap_or_else(|e| e.into_inner()).push((root, env));
        Ok(v["id"].as_str().unwrap_or_default().to_string())
    }

    /// `--workspaces sandbox`: the sandbox's clone publishes, sends what its hooks queued and takes the news, now (what
    /// its forwarding process does in the background): so that a scripted run does not depend on timing.
    fn settle_sandbox(&self, cwd: &Path) {
        if self.sandbox_env_at(cwd).is_some() {
            self.cli(&["workspace", "publish"], cwd);
        }
    }

    /// Ground truth: the hidden oracle on the repository `cwd` (default main).
    pub fn oracle(&self, cwd: Option<&Path>) -> (bool, String) {
        harness_run(&self.harness_dir.join("oracle.py"), cwd.unwrap_or(&self.main))
    }

    /// The visible suite on `cwd`, without the --test-seconds sleep.
    pub fn visible(&self, cwd: Option<&Path>) -> (bool, String) {
        harness_run(&self.harness_dir.join("visible.py"), cwd.unwrap_or(&self.main))
    }

    /// The run's mascc state directory.
    pub fn state_dir(&self) -> PathBuf {
        self.home.join("repos").join(mascc_stig_core::home::repo_key(&self.main.join(".git")))
    }

    /// The command that runs mascc: the trace recorder's shim in front of it, or the executable.
    pub fn mascc_command(&self) -> Command {
        let mut c = match &self.recorder {
            Some(r) => {
                let mut c = Command::new(&r.shim[0]);
                c.args(&r.shim[1..]);
                c
            }
            None => Command::new(&self.bin),
        };
        c.envs(self.news_env());
        c
    }

    /// The simulated clock (cfg.call_seconds): ms since the epoch, advancing `call_seconds / agents` per step.
    pub fn sim_now_ms(&self) -> Option<f64> {
        let per_call = self.cfg.call_seconds?;
        Some(SIM_CLOCK_START_MS + (self.res.steps as f64 * per_call * 1000.0 / self.cfg.agents.max(1) as f64).round())
    }

    /// Simulated seconds since the run started (cfg.call_seconds), else None.
    pub fn sim_seconds(&self) -> Option<f64> {
        self.sim_now_ms().map(|t| (t - SIM_CLOCK_START_MS) / 1000.0)
    }

    /// `--delay`'s environment for every mascc process of the run: the news delay (when positive) and, in the sim,
    /// the simulated clock. Empty without `--delay`.
    pub fn news_env(&self) -> Vec<(String, String)> {
        let mut env = Vec::new();
        if let Some(d) = self.cfg.delay_s.filter(|d| *d > 0.0) {
            env.push(("MASCC_TEST_NEWS_DELAY_MS".to_string(), ((d * 1000.0).round() as i64).to_string()));
        }
        if let Some(t) = self.sim_now_ms() {
            env.push(("MASCC_NOW".to_string(), (t as i64).to_string()));
        }
        // Clones publish at every write: the scripted agents act at once, and the run must not depend on timing.
        if self.cfg.workspaces != Workspaces::Worktree {
            env.push(("MASCC_TEST_PUBLISH_INTERVAL_MS".to_string(), "0".to_string()));
        }
        env
    }

    /// The trace recorder's environment (none without cfg.trace).
    pub fn trace_env(&self) -> Vec<(String, String)> {
        self.recorder.as_ref().map(TraceRecorder::env).unwrap_or_default()
    }

    /// With cfg.trace: write the trace (<trace>/<name>.trace.json and .bundle).
    pub fn finish_trace(&mut self, name: &str, source: &str) -> Result<Option<PathBuf>, String> {
        let (Some(rec), Some(dir)) = (self.recorder.take(), self.cfg.trace.clone()) else { return Ok(None) };
        rec.finish(&self.main, &dir.join(name).to_string_lossy(), source)?;
        Ok(Some(dir.join(format!("{name}.trace.json"))))
    }

    pub fn cli(&self, args: &[&str], cwd: &Path) -> CliOut {
        let mut c = self.mascc_command();
        c.args(args).current_dir(cwd).envs(GIT_ENV).env("MASCC_HOME", &self.home).env("MASCC_DAEMON", "off").env("MASCC_TEST_TIERS", crate::tiers_env()).envs(self.trace_env()).stdin(Stdio::null());
        if let Some(env) = self.sandbox_env_at(cwd) {
            c.envs(env);
        }
        let out = c.output().expect("mascc runs");
        CliOut {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    pub fn hook(&mut self, payload: &Value, task: Option<&str>) -> HookOut {
        let t0 = Instant::now();
        let mut c = self.mascc_command();
        c.arg("hook")
            .current_dir(payload["cwd"].as_str().unwrap_or("."))
            .env("MASCC_HOME", &self.home)
            .env("MASCC_DAEMON", "off").env("MASCC_TEST_TIERS", crate::tiers_env())
            .envs(self.trace_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let cwd = PathBuf::from(payload["cwd"].as_str().unwrap_or("."));
        if let Some(env) = self.sandbox_env_at(&cwd) {
            c.envs(env);
        }
        if let Some(t) = task {
            c.env("MASCC_TASK", t);
        }
        let mut child = c.spawn().expect("mascc hook runs");
        let input = mascc_stig_core::json::stringify(payload);
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let out = child.wait_with_output().expect("mascc hook ends");
        self.res.hook_ms += ms_since(t0);
        self.res.hook_calls += 1;
        self.settle_sandbox(&cwd);
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.is_empty() {
            return HookOut::default();
        }
        match serde_json::from_str::<Value>(&stdout) {
            Ok(o) => {
                let h = &o["hookSpecificOutput"];
                HookOut {
                    context: h["additionalContext"].as_str().map(String::from),
                    decision: h["permissionDecision"].as_str().map(String::from),
                }
            }
            Err(_) => HookOut::default(),
        }
    }

    /// Ground-truth evaluation, excluded from wall time.
    pub fn measure<T>(&mut self, f: impl FnOnce(&mut Run) -> T) -> T {
        let t0 = Instant::now();
        let v = f(self);
        self.measure_ms += ms_since(t0);
        v
    }

    pub fn measured_ms(&self) -> f64 {
        self.measure_ms
    }

    /// The agents' tool calls so far.
    pub fn tool_calls(&self) -> u64 {
        self.tool_seq
    }

    fn next_tool_id(&mut self) -> String {
        self.tool_seq += 1;
        format!("toolu_bench_{}", self.tool_seq)
    }
}

/// Does the mascc executable `bin` accept `warn.relevance: <mode>`? Checked in a scratch repository with `mascc policy
/// validate`, before a sweep starts any agent. Err: mascc's message, with the executable and the mode.
pub fn check_relevance(bin: &Path, mode: &str) -> Result<(), String> {
    let dir = tempfile::Builder::new()
        .prefix("mascc-bench-relevance-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let home = dir.path().join("home");
    let mascc = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .current_dir(&repo)
            .env("MASCC_HOME", &home)
            .env("MASCC_DAEMON", "off").env("MASCC_TEST_TIERS", crate::tiers_env())
            .envs(GIT_ENV)
            .stdin(Stdio::null())
            .output()
    };
    let o = mascc(&["setup", "--no-hooks"]).map_err(|e| format!("{}: {e}", bin.display()))?;
    if !o.status.success() {
        return Err(format!(
            "{} setup: {}",
            bin.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    let state = home.join("repos").join(mascc_stig_core::home::repo_key(
        &fs::canonicalize(&repo).unwrap_or(repo.clone()).join(".git"),
    ));
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    fs::write(
        state.join("policy.json"),
        mascc_stig_core::json::pretty(&json!({"version": 1, "warn": {"relevance": mode}})),
    )
    .map_err(|e| e.to_string())?;
    let o = mascc(&["policy", "validate"]).map_err(|e| format!("{}: {e}", bin.display()))?;
    if o.status.success() {
        return Ok(());
    }
    let why = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout).trim(),
        String::from_utf8_lossy(&o.stderr).trim()
    );
    let why = why
        .split_once(": warn.relevance")
        .map(|(_, w)| format!("warn.relevance{w}"))
        .unwrap_or(why);
    Err(format!(
        "--relevance {mode}: the mascc under test ({}) does not accept this mode: {why}",
        bin.display()
    ))
}

/// The policy's `warn` section: delivery, and `--relevance` when given.
fn warn_policy(c: &Condition, relevance: Option<&str>) -> Value {
    let mut w =
        json!({ "enabled": c.notify, "max_per_delivery": 10, "uncommitted": c.uncommitted });
    if let Some(r) = relevance {
        w["relevance"] = Value::from(r);
    }
    w
}

/// Every file of a workspace (relative paths, sorted), without git's own and Python's caches.
fn repo_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "__pycache__" {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a regex"))
}

/// `text.split('\n').length`.
fn split_len(text: &str) -> usize {
    text.split('\n').count()
}

/// The arguments of a parameter list: `a, b` → 2 (empty parts don't count).
fn count_args(list: &str) -> usize {
    list.split(',').filter(|s| !s.trim().is_empty()).count()
}

/// `text.replace(/(?<!def )\b((?:m<module>\.)?<fn>)\(([^()]*)\)/g, f)`: calls of `fn`, not its definition.
fn replace_calls(text: &str, module: &str, fname: &str, f: impl Fn(&str, &str, &str) -> String) -> String {
    let r = Regex::new(&format!(r"\b((?:m{}\.)?{})\(([^()]*)\)", regex::escape(module), regex::escape(fname))).expect("a regex");
    let mut out = String::new();
    let mut last = 0;
    let mut pos = 0;
    while pos <= text.len() {
        let Some(c) = r.captures_at(text, pos) else { break };
        let m = c.get(0).expect("a match");
        if text[..m.start()].ends_with("def ") {
            // The lookbehind fails here: the engine tries the next position.
            pos = m.start() + text[m.start()..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str(&f(m.as_str(), &c[1], &c[2]));
        last = m.end();
        pos = if m.end() > m.start() { m.end() } else { m.end() + 1 };
    }
    out.push_str(&text[last..]);
    out
}

/// The signature changes a notice announces: `` `def f(x)` → `def f(x, p1)` `` (the same function on both sides).
fn announced_signatures(context: &str) -> Vec<(String, usize)> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(&R, r"`def (f\d+_\d+)\(([^)]*)\):?` → `def (f\d+_\d+)\(([^)]*)\):?`");
    let mut out = Vec::new();
    let mut pos = 0;
    while pos <= context.len() {
        let Some(c) = r.captures_at(context, pos) else { break };
        let m = c.get(0).expect("a match");
        if c[1] == c[3] {
            out.push((c[1].to_string(), count_args(&c[4])));
            pos = m.end();
        } else {
            pos = m.start() + 1;
        }
    }
    out
}

#[derive(Debug, Clone)]
enum StepKind {
    Read(String),
    Bump { module: String, fname: String, salt: u64 },
    SigGrep(Task),
    SigEdit(Task),
    UpdateCaller(Task, String),
    CallerAppend(Task),
    CallerTest(Task),
    CallerRecheck(Task),
    Sync,
    Rebase { resolve: bool },
    RereadIfExists(String),
    FixUses(String),
    /// A feature of the long workloads: read what it uses; add to one unit (a page or a module); bring main in and
    /// re-check its references after a warning (`wait`: before integrating, wait for the change to land).
    FeatStart,
    FeatUnit(usize),
    FeatCatchUp {
        wait: bool,
    },
    /// `--workload branches`: after its branch failed to land on main (main merged into the branch), read the target
    /// again and rewrite every unit with its current form.
    FeatFix,
    /// `--workload branches`: one repair agent fixes each of its person's tasks in turn (as `plan_fix` does for one).
    FixTask(Task),
    /// A disruptor: change its target from a version; find the references to it (`chain`: then go on to the
    /// revision); update one file's.
    DisChange(usize),
    DisGrep {
        from: usize,
        chain: bool,
    },
    DisUpdate(usize, String),
    /// A disruptor's wait before its revision (a shell call, `python3 -c "import time; time.sleep(20)"`).
    Sleep,
    /// `--refused`: a shell command Claude Code refuses after its hooks ran.
    Refused,
}

#[derive(Debug, Clone)]
struct Step {
    id: u64,
    kind: StepKind,
}

/// One simulated agent: one task in its own workspace, or (long-lived) a sequence of tasks on one branch.
struct Agent {
    wt: PathBuf,
    branch: String,
    session: String,
    prompt: String,
    task: Task,
    batch: Vec<Task>,
    recovering: bool,
    waiting: bool,
    wait_epoch: u64,
    wait_since: Option<u64>,
    no_defer: bool,
    worker: Option<usize>,
    sessions: u64,
    tasks_started: usize,
    turns: u64,
    steps: Vec<Step>,
    step_seq: u64,
    denied: bool,
    blocked: bool,
    deny_retries: HashMap<u64, u32>,
    known_arity: HashMap<String, usize>,
    done: bool,
    recoveries: u32,
    degraded: bool,
    /// The callers a signature task's search found (its snapshot), for the edit step after it.
    sig_callers: Vec<String>,
    /// Functions whose new signature a warning announced to this agent (the `--delay` measures).
    told: HashSet<String>,
    /// A warning told this caller its target's new signature (time to awareness is counted once).
    aware: bool,
    /// This caller's call follows a signature a warning announced: it adapted before integrating.
    adapted: bool,
    /// Its workspace is a clone (`--workspaces`).
    clone: bool,
    /// `--workspaces sandbox`: its workspace's id (a sandbox).
    sandbox: Option<String>,
    /// A feature of the long workloads: how it refers to its target now (an anchor and a key path, a key path, or a
    /// helper call), the target files' text when it read them, the units done, whether a warning named its target
    /// since, and how long it has waited for the change to land.
    form: Vec<String>,
    snapshot: Vec<(String, String)>,
    units_done: Vec<usize>,
    told_target: bool,
    catch_waits: u32,
}

fn attempt_suffix(attempt: u32) -> String {
    if attempt > 0 {
        format!("r{attempt}")
    } else {
        String::new()
    }
}

impl Agent {
    fn new(run: &mut Run, task: Task, attempt: u32, worker: Option<usize>) -> Agent {
        let branch = match worker {
            None => format!("t{}{}{}", task.id, attempt_suffix(attempt), run.branch_suffix),
            Some(w) => format!("w{w}"),
        };
        let wt = run.root.join(format!("wt-{branch}"));
        let session = format!("bench-{}-{branch}{}", run.cfg.condition.name, if worker.is_none() { "" } else { "-s0" });
        let prompt = format!("p_{session}");
        let mut a = Agent {
            wt,
            branch,
            session,
            prompt,
            task: task.clone(),
            batch: Vec::new(),
            recovering: false,
            waiting: false,
            wait_epoch: 0,
            wait_since: None,
            no_defer: false,
            worker,
            sessions: 0,
            tasks_started: 0,
            turns: 0,
            steps: Vec::new(),
            step_seq: 0,
            denied: false,
            blocked: false,
            deny_retries: HashMap::new(),
            known_arity: HashMap::new(),
            done: false,
            recoveries: attempt,
            degraded: false,
            sig_callers: Vec::new(),
            told: HashSet::new(),
            aware: false,
            adapted: false,
            clone: false,
            sandbox: None,
            form: Vec::new(),
            snapshot: Vec::new(),
            units_done: Vec::new(),
            told_target: false,
            catch_waits: 0,
        };
        let n = run.made;
        run.made += 1;
        a.clone = run.cfg.workspaces.nth_is_clone(n);
        if run.cfg.workspaces == Workspaces::Sandbox {
            let id = run.new_sandbox(n, &a.branch, &a.wt.clone()).unwrap_or_else(|e| panic!("{e}"));
            a.sandbox = Some(id);
        } else if a.clone {
            let (main, wt) = (run.main.clone(), a.wt.to_string_lossy().into_owned());
            let r = run.cli(&["workspace", "new", "--kind", "clone", &a.branch, "--branch", &a.branch, "--dir", &wt, "--from", &run.target.clone(), "--target", &run.target.clone()], &main);
            assert_eq!(r.code, 0, "mascc workspace new --kind clone {}: {}", a.branch, r.stderr);
        } else {
            git(&run.main, &["worktree", "add", "-q", "-b", &a.branch, &a.wt.to_string_lossy(), &run.target]);
        }
        run.hook(&json!({ "hook_event_name": "SessionStart", "session_id": a.session, "cwd": a.wt.to_string_lossy(), "source": "startup" }), None);
        if worker.is_none() {
            if run.cfg.refused {
                a.push(StepKind::Refused);
            }
            a.plan();
        } else {
            a.start_task(run, task, attempt);
        }
        a
    }

    /// MASCC_TASK: the task across redos (per-task mode); none for long-lived branches.
    fn task_key(&self) -> Option<String> {
        self.worker.is_none().then(|| format!("task-{}", self.task.id))
    }

    fn push(&mut self, kind: StepKind) {
        self.step_seq += 1;
        self.steps.push(Step { id: self.step_seq, kind });
    }

    /// Long-lived: begin the next task as a new user turn, in a new session every `session_every` tasks.
    fn start_task(&mut self, run: &mut Run, task: Task, attempt: u32) {
        let life = run.cfg.lifetime.clone().expect("long-lived");
        self.task = task.clone();
        self.recoveries = attempt;
        self.done = false;
        self.degraded = false;
        self.recovering = false;
        if self.tasks_started > 0 && self.tasks_started.is_multiple_of(life.session_every) {
            run.hook(&json!({ "hook_event_name": "SessionEnd", "session_id": self.session, "cwd": self.wt.to_string_lossy(), "reason": "exit" }), None);
            self.sessions += 1;
            self.session = format!("bench-{}-{}-s{}", run.cfg.condition.name, self.branch, self.sessions);
            run.hook(&json!({ "hook_event_name": "SessionStart", "session_id": self.session, "cwd": self.wt.to_string_lossy(), "source": "startup" }), None);
        }
        self.tasks_started += 1;
        self.new_turn(&format!("t{}{}", task.id, attempt_suffix(attempt)));
        if life.sync {
            self.push(StepKind::Sync);
        }
        self.plan();
    }

    fn new_turn(&mut self, label: &str) {
        self.turns += 1;
        self.prompt = format!("p_{}_{}_{label}", self.session, self.turns);
        self.known_arity.clear();
    }

    fn sync(&mut self, run: &mut Run) {
        let before = git(&self.wt, &["rev-parse", "HEAD"]);
        if git_ok(&self.wt, &["rebase", "-q", &run.target]) {
            if git(&self.wt, &["rev-parse", "HEAD"]) != before {
                run.res.syncs += 1;
            }
        } else {
            git_ok(&self.wt, &["rebase", "--abort"]);
            run.res.sync_conflicts += 1;
        }
    }

    fn commit_message(&self) -> String {
        format!("task {}: {} {}", self.task.id, self.task.kind.as_str(), self.task.target)
    }

    /// Long-lived: commit the finished task; true if it changed anything (then it joins the batch).
    fn commit_task(&mut self) -> bool {
        git(&self.wt, &["add", "-A"]);
        if git(&self.wt, &["status", "--porcelain"]).is_empty() {
            return false;
        }
        git(&self.wt, &["commit", "-q", "-m", &self.commit_message()]);
        self.batch.push(self.task.clone());
        true
    }

    /// Long-lived: discard the branch's unlanded work and tell mascc the transaction aborted.
    fn discard(&mut self, run: &mut Run, reason: &str) {
        git_ok(&self.wt, &["rebase", "--abort"]);
        let mut args = vec!["abort", "--reason", reason];
        if reason == "given up" {
            args.push("--release");
        }
        run.cli(&args, &self.wt);
        run.land_epoch += 1;
        git(&self.wt, &["reset", "-q", "--hard", &run.target]);
        git(&self.wt, &["clean", "-qfd"]);
        self.batch.clear();
        self.steps.clear();
    }

    /// Long-lived: drop batch tasks whose commit a rebase removed as already on main. Returns them.
    fn prune_subsumed(&mut self, target: &str) -> Vec<Task> {
        if self.worker.is_none() {
            return Vec::new();
        }
        static R: OnceLock<Regex> = OnceLock::new();
        let r = re(&R, r"^task (\d+):");
        let log = git(&self.wt, &["log", "--format=%s", &format!("{target}..HEAD")]);
        let present: HashSet<usize> = log.split('\n').filter_map(|l| r.captures(l).and_then(|c| c[1].parse().ok())).collect();
        let (keep, gone): (Vec<Task>, Vec<Task>) = self.batch.drain(..).partition(|t| present.contains(&t.id));
        self.batch = keep;
        gone
    }

    fn units(&self) -> Vec<Task> {
        if self.worker.is_none() {
            vec![self.task.clone()]
        } else {
            self.batch.clone()
        }
    }

    fn label(&self) -> String {
        if self.worker.is_none() {
            format!("{} ({} {}, recoveries {})", self.branch, self.task.kind.as_str(), self.task.target, self.recoveries)
        } else {
            format!("{} [{}]", self.branch, task_list(&self.batch))
        }
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.wt.join(rel)
    }

    fn read_text(&self, rel: &str) -> String {
        fs::read_to_string(self.file(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// One tool call: Pre → (the tool runs: mutate) → Post. None if denied.
    fn tool(&mut self, run: &mut Run, tool: &str, input: Value, mutate: Option<&dyn Fn()>, response: &dyn Fn() -> Value) -> Option<Vec<String>> {
        let id = run.next_tool_id();
        let base = json!({ "session_id": self.session, "cwd": self.wt.to_string_lossy(), "tool_name": tool, "tool_input": input, "tool_use_id": id, "prompt_id": self.prompt });
        let task = self.task_key();
        let mut pre = base.clone();
        pre["hook_event_name"] = Value::from("PreToolUse");
        let pre = run.hook(&pre, task.as_deref());
        let mut contexts = Vec::new();
        if let Some(c) = pre.context {
            contexts.push(c);
        }
        if pre.decision.as_deref() == Some("deny") {
            run.res.denies += 1;
            self.denied = true;
            return None;
        }
        if let Some(m) = mutate {
            m();
        }
        let mut post = base;
        post["hook_event_name"] = Value::from("PostToolUse");
        post["tool_response"] = response();
        post["duration_ms"] = Value::from(1);
        let batch = json!({ "hook_event_name": "PostToolBatch", "session_id": self.session, "cwd": self.wt.to_string_lossy(),
                            "tool_calls": [{ "tool_name": tool, "tool_input": post["tool_input"], "tool_use_id": post["tool_use_id"] }] });
        let post = run.hook(&post, task.as_deref());
        if let Some(c) = post.context {
            contexts.push(c);
        }
        // Claude Code's shape (`--refused`): each call is a batch of one, which a PostToolBatch ends.
        if run.cfg.refused {
            if let Some(c) = run.hook(&batch, task.as_deref()).context {
                contexts.push(c);
            }
        }
        static R: OnceLock<Regex> = OnceLock::new();
        let r = re(&R, r"(?m)^- \[");
        for c in &contexts {
            let n = r.find_iter(c).count() as u64;
            run.res.notices_delivered += n;
            let id = self.task.id.to_string();
            if let Some(m) = run.res.warnings_by_task.as_mut() {
                *m.entry(id.clone()).or_insert(0) += n;
            }
            if let Some(m) = run.res.warning_chars_by_task.as_mut() {
                *m.entry(id).or_insert(0) += c.chars().count() as u64;
            }
        }
        Some(contexts)
    }

    /// A shell command Claude Code refuses after the hooks' PreToolUse ("A variable in this command can't be checked
    /// before it runs"): no Post event, only the batch's PostToolBatch lists it.
    fn refused(&mut self, run: &mut Run) {
        let id = run.next_tool_id();
        let input = json!({ "command": "for f in pkg/*.py; do wc -l \"$f\"; done", "description": "Count lines" });
        let base = json!({ "session_id": self.session, "cwd": self.wt.to_string_lossy(), "tool_name": "Bash", "tool_input": input, "tool_use_id": id, "prompt_id": self.prompt });
        let task = self.task_key();
        let mut pre = base.clone();
        pre["hook_event_name"] = Value::from("PreToolUse");
        run.hook(&pre, task.as_deref());
        let batch = json!({ "hook_event_name": "PostToolBatch", "session_id": self.session, "cwd": self.wt.to_string_lossy(),
                            "tool_calls": [{ "tool_name": "Bash", "tool_input": input, "tool_use_id": id }] });
        run.hook(&batch, task.as_deref());
    }

    fn read_response(abs: &Path, text: &str, n: usize) -> Value {
        json!({ "type": "text", "file": { "filePath": abs.to_string_lossy(), "content": text, "startLine": 1, "numLines": n, "totalLines": n } })
    }

    fn read(&mut self, run: &mut Run, rel: &str) {
        let abs = self.file(rel);
        let text = self.read_text(rel);
        let n = split_len(&text) - usize::from(text.ends_with('\n'));
        let ctx = self.tool(run, "Read", json!({ "file_path": abs.to_string_lossy() }), None, &|| Self::read_response(&abs, &text, n));
        self.react(run, ctx, Some(rel));
    }

    fn grep(&mut self, run: &mut Run, pattern: &Regex, display: &str) -> Vec<String> {
        let mut hits = Vec::new();
        for dir in ["pkg", "tests"] {
            let mut names: Vec<String> =
                fs::read_dir(self.file(dir)).expect("readdir").filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            for f in names {
                let rel = format!("{dir}/{f}");
                if f.ends_with(".py") && pattern.is_match(&fs::read_to_string(self.file(&rel)).unwrap_or_default()) {
                    hits.push(rel);
                }
            }
        }
        let abs: Vec<String> = hits.iter().map(|h| self.file(h).to_string_lossy().into_owned()).collect();
        let n = hits.len();
        let ctx = self.tool(run, "Grep", json!({ "pattern": display, "path": self.wt.to_string_lossy() }), None, &|| {
            json!({ "mode": "files_with_matches", "filenames": abs, "numFiles": n })
        });
        self.react(run, ctx, None);
        hits
    }

    fn write(&mut self, run: &mut Run, rel: &str, content: &str) -> bool {
        let abs = self.file(rel);
        let ctx = self.tool(
            run,
            "Write",
            json!({ "file_path": abs.to_string_lossy(), "content": content }),
            Some(&|| fs::write(&abs, content).expect("write")),
            &|| json!({ "type": "update", "filePath": abs.to_string_lossy() }),
        );
        if ctx.is_none() {
            return false;
        }
        self.react(run, ctx, Some(rel));
        true
    }

    fn edit(&mut self, run: &mut Run, rel: &str, from: &str, to: &str) -> bool {
        let abs = self.file(rel);
        let before = self.read_text(rel);
        if !before.contains(from) {
            return false;
        }
        let ctx = self.tool(
            run,
            "Edit",
            json!({ "file_path": abs.to_string_lossy(), "old_string": from, "new_string": to }),
            Some(&|| fs::write(&abs, before.replacen(from, to, 1)).expect("write")),
            &|| json!({ "filePath": abs.to_string_lossy(), "oldString": from, "newString": to, "originalFile": before, "replaceAll": false, "userModified": false }),
        );
        if ctx.is_none() {
            return false;
        }
        self.react(run, ctx, Some(rel));
        true
    }

    /// Reaction model. `adapt`: learn new signatures announced in notices.
    fn react(&mut self, run: &mut Run, contexts: Option<Vec<String>>, rel: Option<&str>) {
        let Some(contexts) = contexts.filter(|c| !c.is_empty()) else { return };
        if run.cfg.reaction == Reaction::Ignore {
            return;
        }
        if run.cfg.reaction == Reaction::Reread {
            if let Some(rel) = rel {
                let abs = self.file(rel);
                let text = self.read_text(rel);
                let n = split_len(&text);
                self.tool(run, "Read", json!({ "file_path": abs.to_string_lossy() }), None, &|| Self::read_response(&abs, &text, n));
                return;
            }
        }
        if self.task.kind == TaskKind::Feature && run.changed_at.contains_key(&self.task.target) && contexts.iter().any(|c| names_target(c, &self.task.target)) {
            self.told_target = true;
            let now = run.sim_seconds();
            let t0 = run.changed_at.get(&self.task.target).copied();
            if let Some(p) = run.res.pairs.as_mut().and_then(|ps| ps.iter_mut().find(|p| p.feature == self.task.id)) {
                if !p.told {
                    p.told = true;
                    if let (Some(now), Some(t0)) = (now, t0) {
                        p.aware_s = Some(now - t0);
                    }
                }
            }
        }
        for c in &contexts {
            for (f, n) in announced_signatures(c) {
                if f == self.task.target && self.task.kind == TaskKind::Caller && !self.aware {
                    self.aware = true;
                    if let (Some(t0), Some(now), Some(xs)) = (run.sig_at.get(&f).copied(), run.sim_seconds(), run.res.aware_s.as_mut()) {
                        xs.push(now - t0);
                    }
                }
                self.told.insert(f.clone());
                self.known_arity.insert(f, n);
            }
        }
    }

    fn arity_of(&self, fname: &str, module_rel: &str) -> usize {
        let r = Regex::new(&format!(r"def {}\(([^)]*)\)", regex::escape(fname))).expect("a regex");
        r.captures(&self.read_text(module_rel)).map_or(1, |c| count_args(&c[1]))
    }

    /// `--workload branches`: the agent that repairs a task after its branch failed to land on main (main is merged
    /// into the branch): a feature rewrites its units with its target's current form, a disruptor updates the
    /// references to its target that main brought in.
    fn plan_fix(&mut self, also: &[Task]) {
        self.steps.clear();
        if !also.is_empty() {
            for t in std::iter::once(self.task.clone()).chain(also.iter().cloned()) {
                self.push(StepKind::FixTask(t));
            }
            return;
        }
        match self.task.kind {
            TaskKind::Feature => self.push(StepKind::FeatFix),
            TaskKind::Disruptor => {
                for v in 0..text::final_version(self.task.revise) {
                    self.push(StepKind::DisGrep { from: v, chain: false });
                }
            }
            _ => self.plan(),
        }
    }

    fn plan(&mut self) {
        let t = self.task.clone();
        let module = format!("pkg/m{}.py", t.target_module);
        match t.kind {
            TaskKind::Body => {
                self.push(StepKind::Read(module.clone()));
                self.push(StepKind::Bump { module, fname: t.target.clone(), salt: t.salt });
            }
            TaskKind::Sweep => {
                self.push(StepKind::Read(module.clone()));
                static R: OnceLock<Regex> = OnceLock::new();
                let r = re(&R, r"(?m)^def (f\d+_\d+)\(");
                let fns: Vec<String> = r.captures_iter(&self.read_text(&module)).map(|c| c[1].to_string()).collect();
                for (i, f) in fns.into_iter().enumerate() {
                    self.push(StepKind::Bump { module: module.clone(), fname: f, salt: t.salt + i as u64 + 1 });
                }
                self.push(StepKind::Read(format!("tests/test_m{}.py", t.target_module)));
            }
            TaskKind::Feature => {
                self.push(StepKind::FeatStart);
                for m in t.modules.clone().unwrap_or_default() {
                    self.push(StepKind::FeatUnit(m));
                    self.push(StepKind::FeatCatchUp { wait: false });
                }
                self.push(StepKind::FeatCatchUp { wait: true });
            }
            TaskKind::Disruptor => {
                self.push(StepKind::Read(text::watched_file(&t)));
                self.push(StepKind::DisChange(0));
                self.push(StepKind::DisGrep {
                    from: 0,
                    chain: true,
                });
            }
            TaskKind::Signature => {
                self.sig_callers.clear();
                self.push(StepKind::Read(module));
                self.push(StepKind::SigGrep(t.clone()));
                self.push(StepKind::SigEdit(t));
            }
            _ => {
                let cm = t.caller_module.expect("a caller module");
                self.push(StepKind::Read(module));
                self.push(StepKind::Read(format!("pkg/m{cm}.py")));
                self.push(StepKind::CallerAppend(t.clone()));
                if !t.untested {
                    self.push(StepKind::CallerTest(t.clone()));
                }
                self.push(StepKind::CallerRecheck(t));
            }
        }
    }

    fn bump(&mut self, run: &mut Run, module: &str, fname: &str, salt: u64) {
        let text = self.read_text(module);
        let r = Regex::new(&format!(r"(def {}\([^)]*\):\n    return .*\+ )(\d+)", regex::escape(fname))).expect("a regex");
        if let Some(c) = r.captures(&text) {
            let (whole, head) = (c[0].to_string(), c[1].to_string());
            self.edit(run, module, &whole, &format!("{head}{}", (salt % 9) + 1));
        }
    }

    fn call_args(&self, t: &Task) -> String {
        let module = format!("pkg/m{}.py", t.target_module);
        let arity = self.known_arity.get(&t.target).copied().unwrap_or_else(|| self.arity_of(&t.target, &module));
        let mut args = vec!["x".to_string()];
        args.extend((1..arity).map(|_| "1".to_string()));
        args.join(", ")
    }

    fn exec(&mut self, run: &mut Run, kind: StepKind) {
        match kind {
            StepKind::Read(rel) => self.read(run, &rel),
            StepKind::Refused => self.refused(run),
            StepKind::Bump { module, fname, salt } => self.bump(run, &module, &fname, salt),
            StepKind::SigGrep(t) => {
                let r = Regex::new(&format!(r"\b{}\(", regex::escape(&t.target))).expect("a regex");
                self.sig_callers = self.grep(run, &r, &format!(r"{}\(", t.target));
            }
            StepKind::SigEdit(t) => {
                let module = format!("pkg/m{}.py", t.target_module);
                let text = self.read_text(&module);
                let r = Regex::new(&format!(r"def {}\(([^)]*)\):", regex::escape(&t.target))).expect("a regex");
                let Some(c) = r.captures(&text) else { return };
                let mut params: Vec<String> = c[1].split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                params.push(format!("p{}", params.len()));
                let whole = c[0].to_string();
                self.edit(run, &module, &whole, &format!("def {}({}):", t.target, params.join(", ")));
                if let Some(now) = run.sim_seconds() {
                    run.sig_at.insert(t.target.clone(), now);
                }
                for rel in self.sig_callers.clone() {
                    self.push(StepKind::UpdateCaller(t.clone(), rel));
                }
            }
            StepKind::UpdateCaller(t, rel) => {
                let before = self.read_text(&rel);
                let after = replace_calls(&before, &t.target_module.to_string(), &t.target, |_, f, args| format!("{f}({args}, 1)"));
                if after != before {
                    self.write(run, &rel, &after);
                }
            }
            StepKind::CallerAppend(t) => {
                let cmod = format!("pkg/m{}.py", t.caller_module.expect("a caller module"));
                let g = format!("g{}_{}", t.id, t.salt % 1000);
                let text = self.read_text(&cmod);
                let content = format!("{text}\n\ndef {g}(x):\n    return m{}.{}({}) + 1\n", t.target_module, t.target, self.call_args(&t));
                if self.told.contains(&t.target) {
                    self.adapted = true;
                }
                self.write(run, &cmod, &content);
            }
            StepKind::CallerTest(t) => {
                let cm = t.caller_module.expect("a caller module");
                let ctest = format!("tests/test_m{cm}.py");
                let g = format!("g{}_{}", t.id, t.salt % 1000);
                let text = self.read_text(&ctest);
                self.write(run, &ctest, &format!("{text}\n\ndef test_{g}():\n    assert isinstance(m{cm}.{g}(1), int)\n"));
            }
            StepKind::CallerRecheck(t) => {
                if run.cfg.reaction != Reaction::Adapt {
                    return;
                }
                let cmod = format!("pkg/m{}.py", t.caller_module.expect("a caller module"));
                let g = format!("g{}_{}", t.id, t.salt % 1000);
                let text = self.read_text(&cmod);
                let want = format!("m{}.{}({})", t.target_module, t.target, self.call_args(&t));
                // text.slice(text.indexOf(…)): -1 (not found) takes the last character.
                let from = match text.find(&format!("def {g}(")) {
                    Some(i) => i,
                    None => text.char_indices().last().map_or(0, |(i, _)| i),
                };
                let r = Regex::new(&format!(r"m{}\.{}\([^()]*\)", t.target_module, regex::escape(&t.target))).expect("a regex");
                if let Some(have) = r.find(&text[from..]).map(|m| m.as_str().to_string()) {
                    if have != want {
                        if self.told.contains(&t.target) {
                            self.adapted = true;
                        }
                        self.edit(run, &cmod, &format!("    return {have} + 1"), &format!("    return {want} + 1"));
                    }
                }
            }
            StepKind::Sync => self.sync(run),
            StepKind::Rebase { resolve } => {
                if !self.rebase(run, resolve) {
                    self.degraded = true;
                    self.steps.clear();
                }
            }
            StepKind::RereadIfExists(rel) => {
                if self.file(&rel).exists() {
                    self.read(run, &rel);
                }
            }
            StepKind::FixUses(f) => self.fix_uses(run, &f),
            StepKind::FeatStart => {
                for rel in self.target_files() {
                    self.read(run, &rel);
                }
                self.snapshot = self
                    .target_files()
                    .iter()
                    .map(|r| (r.clone(), self.read_text(r)))
                    .collect();
                self.form = self.current_form();
            }
            StepKind::FeatUnit(m) => self.feature_unit(run, m),
            StepKind::FeatCatchUp { wait } => self.catch_up(run, wait),
            StepKind::FixTask(t) => {
                let own = std::mem::replace(&mut self.task, t);
                match self.task.kind {
                    TaskKind::Feature => self.exec(run, StepKind::FeatFix),
                    TaskKind::Disruptor => {
                        for v in 0..text::final_version(self.task.revise) {
                            for rel in repo_files(&self.wt) {
                                if let Some(after) = self.updated_refs(v, &rel) {
                                    self.read(run, &rel);
                                    self.write(run, &rel, &after);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                self.task = own;
            }
            StepKind::FeatFix => {
                for rel in self.target_files() {
                    self.read(run, &rel);
                }
                self.snapshot = self.target_files().iter().map(|r| (r.clone(), self.read_text(r))).collect();
                self.form = self.current_form();
                self.units_done = self.task.modules.clone().unwrap_or_default();
                for m in self.units_done.clone() {
                    for (rel, add) in self.addition(m) {
                        let text = self.read_text(&rel);
                        let fresh = replace_addition(&text, &self.task, m, &add);
                        if fresh != text {
                            self.write(run, &rel, &fresh);
                        }
                    }
                }
            }
            StepKind::DisChange(from) => {
                let rel = text::watched_file(&self.task);
                let before = self.read_text(&rel);
                let change = self.task.change.expect("a disruptor's change");
                let after = match text::area(&self.task.target) {
                    Some(a) => script::change_target(a, change, from, &before),
                    None => script::change_helper(&self.task.target, change, from, &before),
                };
                if self.write(run, &rel, &after) {
                    let now = run.sim_seconds().unwrap_or(0.0);
                    run.changed_at
                        .entry(self.task.target.clone())
                        .or_insert(now);
                }
            }
            StepKind::DisGrep { from, chain } => {
                let hits: Vec<String> = repo_files(&self.wt)
                    .into_iter()
                    .filter(|rel| self.updated_refs(from, rel).is_some())
                    .collect();
                let abs: Vec<String> = hits
                    .iter()
                    .map(|h| self.file(h).to_string_lossy().into_owned())
                    .collect();
                let n = hits.len();
                let ctx = self.tool(
                    run,
                    "Grep",
                    json!({ "pattern": self.task.target, "path": self.wt.to_string_lossy() }),
                    None,
                    &|| json!({ "mode": "files_with_matches", "filenames": abs, "numFiles": n }),
                );
                self.react(run, ctx, None);
                for rel in hits {
                    self.push(StepKind::DisUpdate(from, rel));
                }
                if chain && from + 1 < text::final_version(self.task.revise) {
                    for _ in 0..3 {
                        self.push(StepKind::Sleep);
                    }
                    self.push(StepKind::DisChange(from + 1));
                    self.push(StepKind::DisGrep {
                        from: from + 1,
                        chain: true,
                    });
                }
            }
            StepKind::DisUpdate(from, rel) => {
                self.read(run, &rel);
                if let Some(after) = self.updated_refs(from, &rel) {
                    self.write(run, &rel, &after);
                }
            }
            StepKind::Sleep => {
                let ctx = self.tool(run, "Bash", json!({ "command": "python3 -c \"import time; time.sleep(20)\"" }), None, &|| {
                    json!({ "stdout": "", "stderr": "", "interrupted": false, "isImage": false })
                });
                self.react(run, ctx, None);
            }
        }
    }

    /// The files a feature reads to learn its target's current form: the area's page and settings, its settings, or
    /// the helper's module.
    fn target_files(&self) -> Vec<String> {
        match (self.task.uses, text::area(&self.task.target)) {
            (Some(Uses::Docs), Some(a)) => vec![
                format!("docs/{}.md", a.name),
                format!("config/{}.json", a.name),
            ],
            (_, Some(a)) => vec![format!("config/{}.json", a.name)],
            _ => vec![format!("pkg/{}.py", self.task.target)],
        }
    }

    /// How the feature refers to its target, from the target files in its workspace now.
    fn current_form(&self) -> Vec<String> {
        let read = |rel: String| fs::read_to_string(self.file(&rel)).unwrap_or_default();
        match (self.task.uses, text::area(&self.task.target)) {
            (Some(Uses::Docs), Some(a)) => vec![
                text::current_anchor(a, &read(format!("docs/{}.md", a.name))).unwrap_or_default(),
                text::current_key(a, &read(format!("config/{}.json", a.name))).unwrap_or_default(),
            ],
            (_, Some(a)) => vec![
                text::current_key(a, &read(format!("config/{}.json", a.name))).unwrap_or_default(),
            ],
            _ => vec![text::helper_call(
                &read(format!("pkg/{}.py", self.task.target)),
                &self.task.target,
            )
            .unwrap_or_default()],
        }
    }

    /// A unit's file and what the feature adds to it, with its current form: a page's section, or a module's function
    /// (and its test).
    fn addition(&self, m: usize) -> Vec<(String, String)> {
        let t = &self.task;
        match (t.uses, text::area(&t.target)) {
            (Some(Uses::Docs), Some(a)) => vec![(
                text::page(a, m),
                text::feature_section(a, t.id, &self.form[0], &self.form[1]),
            )],
            (_, a) => {
                let expr = match a {
                    Some(a) => text::config_get(a, &self.form[0]),
                    None => self.form[0].clone(),
                };
                vec![
                    (
                        format!("pkg/m{m}.py"),
                        script::feature_function(t.id, m, a.is_some(), &expr, t.salt % 9 + 1),
                    ),
                    (format!("tests/test_m{m}.py"), script::feature_test(t.id, m)),
                ]
            }
        }
    }

    fn feature_unit(&mut self, run: &mut Run, m: usize) {
        for (rel, add) in self.addition(m) {
            self.read(run, &rel);
            let text = self.read_text(&rel);
            self.write(run, &rel, &format!("{text}{add}"));
        }
        self.units_done.push(m);
    }

    /// After a warning that named its target (reaction `adapt`): bring main in once the change has landed, read the
    /// target again and rewrite the units done with its current form. `wait`: before integrating, wait for the change
    /// to land (at most 30 steps, re-reading the target meanwhile).
    fn catch_up(&mut self, run: &mut Run, wait: bool) {
        if run.cfg.reaction != Reaction::Adapt || !self.told_target {
            return;
        }
        // Where the change can be brought in from: the agent's own target, or (between branches) main, once the
        // other branch has landed there and this person fetched it.
        let changed_on = |rev: &str| self.snapshot.iter().any(|(rel, text)| git_maybe_show(&self.wt, rev, rel).is_some_and(|m| m.trim_end() != text.trim_end()));
        let from = if changed_on(&run.target) { Some(run.target.clone()) } else { run.outer_main.clone().filter(|m| changed_on(m)) };
        let landed = from.is_some();
        if !landed {
            if wait && self.catch_waits < 30 && !run.foreign.contains(&self.task.target) {
                self.catch_waits += 1;
                let first = self.target_files()[0].clone();
                self.read(run, &first);
                self.steps.insert(
                    0,
                    Step {
                        id: self.step_seq + 1,
                        kind: StepKind::FeatCatchUp { wait: true },
                    },
                );
                self.step_seq += 1;
            }
            return;
        }
        if !git_ok(
            &self.wt,
            &["merge", "-q", "--autostash", "--no-edit", from.as_deref().unwrap_or("main")],
        ) {
            git_ok(&self.wt, &["merge", "--abort"]);
            return;
        }
        for rel in self.target_files() {
            self.read(run, &rel);
        }
        self.snapshot = self
            .target_files()
            .iter()
            .map(|r| (r.clone(), self.read_text(r)))
            .collect();
        let form = self.current_form();
        self.told_target = false;
        if form == self.form {
            return;
        }
        self.form = form;
        for m in self.units_done.clone() {
            for (rel, add) in self.addition(m) {
                let text = self.read_text(&rel);
                let fresh = replace_addition(&text, &self.task, m, &add);
                if fresh != text {
                    self.write(run, &rel, &fresh);
                }
            }
        }
        if let Some(p) = run
            .res
            .pairs
            .as_mut()
            .and_then(|ps| ps.iter_mut().find(|p| p.feature == self.task.id))
        {
            p.rechecked = true;
        }
    }

    /// A file's text with a disruptor's references updated from version `from`; None if it has none.
    fn updated_refs(&self, from: usize, rel: &str) -> Option<String> {
        let t = &self.task;
        let text = fs::read_to_string(self.file(rel)).ok()?;
        let change = t.change?;
        let after = match text::area(&t.target) {
            Some(a)
                if rel != text::watched_file(t)
                    || change == Change::RenameKey
                    || change == Change::NestKey =>
            {
                script::update_refs(a, change, from, &text)
            }
            Some(_) => return None,
            None if rel.ends_with(".py") => script::update_calls(&t.target, change, from, &text),
            None => return None,
        };
        (after != text).then_some(after)
    }

    /// Recover in place after a failed integration: rebase onto main, then (repair) fix the uses of the named functions.
    fn recover(&mut self, strategy: Recovery, failure: &Failure) {
        self.recoveries += 1;
        self.done = false;
        if self.worker.is_some() {
            self.recovering = true;
            self.new_turn(&format!("fix{}", self.recoveries));
        }
        self.push(StepKind::Rebase { resolve: strategy == Recovery::Repair });
        if strategy == Recovery::Repair && self.task.kind == TaskKind::Feature {
            // Told by the rejection: read the target again (main is in after the rebase) and fix the references.
            self.told_target = true;
            self.push(StepKind::FeatCatchUp { wait: false });
            return;
        }
        if strategy == Recovery::Repair && self.task.kind == TaskKind::Disruptor {
            for v in 0..text::final_version(self.task.revise) {
                self.push(StepKind::DisGrep { from: v, chain: false });
            }
            return;
        }
        if strategy == Recovery::Repair {
            for rel in &failure.reread {
                self.push(StepKind::RereadIfExists(rel.clone()));
            }
            for f in &failure.symbols {
                self.push(StepKind::FixUses(f.clone()));
            }
        }
    }

    /// `git rebase main`; with `resolve`, add/add conflicts are resolved by keeping both sides, then read.
    fn rebase(&mut self, run: &mut Run, resolve: bool) -> bool {
        if git_ok(&self.wt, &["-c", "merge.conflictStyle=diff3", "rebase", "-q", &run.target]) {
            return true;
        }
        let conflicted: Vec<String> = git(&self.wt, &["diff", "--name-only", "--diff-filter=U"]).split('\n').filter(|s| !s.is_empty()).map(String::from).collect();
        let mut ok = resolve && !conflicted.is_empty();
        if ok {
            for rel in &conflicted {
                match resolve_add_add(&self.read_text(rel)) {
                    Some(merged) => fs::write(self.file(rel), merged).expect("write"),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            git(&self.wt, &["add", "-A"]);
            ok = git_ok(&self.wt, &["-c", "core.editor=true", "rebase", "--continue"]);
        }
        if !ok {
            git_ok(&self.wt, &["rebase", "--abort"]);
            return false;
        }
        for rel in conflicted {
            self.read(run, &rel);
        }
        true
    }

    /// Repair a write skew on `f`: read its current signature, then update every call with too few arguments.
    fn fix_uses(&mut self, run: &mut Run, f: &str) {
        static R: OnceLock<Regex> = OnceLock::new();
        let Some(c) = re(&R, r"^f(\d+)_\d+$").captures(f) else { return };
        let m = c[1].to_string();
        let module = format!("pkg/m{m}.py");
        if !self.file(&module).exists() {
            return;
        }
        self.read(run, &module);
        let arity = self.arity_of(f, &module);
        self.known_arity.insert(f.to_string(), arity);
        let r = Regex::new(&format!(r"\b{}\(", regex::escape(f))).expect("a regex");
        for rel in self.grep(run, &r, &format!(r"{f}\(")) {
            let before = self.read_text(&rel);
            let after = replace_calls(&before, &m, f, |whole, name, args| {
                let have = count_args(args);
                if have < arity {
                    let mut xs: Vec<String> = args.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
                    xs.extend((0..arity - have).map(|_| "1".to_string()));
                    format!("{name}({})", xs.join(", "))
                } else {
                    whole.to_string()
                }
            });
            if after != before {
                self.write(run, &rel, &after);
            }
        }
    }

    fn step(&mut self, run: &mut Run) {
        if !self.steps.is_empty() {
            let s = self.steps.remove(0);
            run.res.steps += 1;
            self.denied = false;
            self.exec(run, s.kind.clone());
            // Denied by a write lease: wait for the holder and retry (at most 40 times).
            if self.denied {
                let n = self.deny_retries.get(&s.id).copied().unwrap_or(0);
                if n < 40 {
                    self.deny_retries.insert(s.id, n + 1);
                    self.steps.insert(0, s);
                    self.blocked = true;
                }
            } else {
                self.blocked = false;
            }
        }
        if self.steps.is_empty() {
            self.done = true;
        }
    }

    /// Commit any uncommitted work; true if the branch has work main doesn't.
    fn commit(&mut self, target: &str) -> bool {
        git(&self.wt, &["add", "-A"]);
        if !git(&self.wt, &["status", "--porcelain"]).is_empty() {
            git(&self.wt, &["commit", "-q", "-m", &self.commit_message()]);
        }
        git(&self.wt, &["rev-list", "--count", &format!("{target}..HEAD")]) != "0"
    }

    /// `release`: the task is finished without landing, so end its reservation.
    fn remove(&mut self, run: &mut Run, release: Option<&str>) {
        if let Some(reason) = release {
            run.cli(&["abort", "--release", "--reason", reason], &self.wt);
        }
        run.hook(&json!({ "hook_event_name": "SessionEnd", "session_id": self.session, "cwd": self.wt.to_string_lossy(), "reason": "exit" }), None);
        if let Some(id) = &self.sandbox {
            // The sandbox goes: the coordinator forgets its workspace, and its directory is deleted (a sandbox's files
            // are its machine's, which the coordinator never touches).
            let main = run.main.clone();
            run.cli(&["workspace", "remove", id], &main);
            run.forget_sandbox(&self.wt);
            let _ = fs::remove_dir_all(&self.wt);
        } else if self.clone {
            let main = run.main.clone();
            run.cli(&["workspace", "remove", &self.wt.to_string_lossy()], &main);
        } else {
            git_ok(&run.main, &["worktree", "remove", "--force", &self.wt.to_string_lossy()]);
        }
        run.land_epoch += 1;
    }
}

/// Does a warning name a feature's target: its area (its page, its settings, its guides) or its helper?
fn names_target(context: &str, target: &str) -> bool {
    Regex::new(&format!(r"\b{}\b", regex::escape(target))).is_ok_and(|r| r.is_match(context))
}

/// `git show main:<rel>` in a workspace (None: not on main).
fn git_maybe_show(wt: &Path, rev: &str, rel: &str) -> Option<String> {
    let spec = format!("{rev}:{rel}");
    fetch_main_first(wt, &["show", &spec]);
    let out = Command::new("git")
        .args(["show", &spec])
        .current_dir(wt)
        .envs(GIT_ENV)
        .envs(crate::sandboxes::git_path())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A unit's text with the feature's addition replaced by `add` (its section at the end of a page, its function or
/// test in a module).
fn replace_addition(text: &str, t: &Task, m: usize, add: &str) -> String {
    if t.uses == Some(Uses::Docs) {
        return match text.find(&format!("\n## Feature {}:", t.id)) {
            Some(i) => format!("{}{add}", &text[..i]),
            None => text.to_string(),
        };
    }
    let r = Regex::new(&format!(
        r"\n\ndef (?:test_)?feat{}_{m}\(x?\):\n    [^\n]*\n",
        t.id
    ))
    .expect("a regex");
    let add_name = add.trim_start().split('(').next().unwrap_or("").to_string();
    r.replace_all(text, |c: &regex::Captures| {
        if c[0].trim_start().starts_with(&add_name) {
            add.to_string()
        } else {
            c[0].to_string()
        }
    })
    .into_owned()
}

fn task_list(ts: &[Task]) -> String {
    ts.iter().map(|t| format!("t{} {} {}", t.id, t.kind.as_str(), t.target)).collect::<Vec<_>>().join(", ")
}

/// Resolve a diff3-style conflicted file whose every conflict is add/add by keeping both sides, ours first. None if
/// any conflict modifies existing lines.
pub fn resolve_add_add(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("<<<<<<< ") {
            out.push(lines[i]);
            i += 1;
            continue;
        }
        let (mut ours, mut base, mut theirs) = (Vec::new(), Vec::new(), Vec::new());
        let mut part = 0;
        i += 1;
        while i < lines.len() && !lines[i].starts_with(">>>>>>> ") {
            if lines[i].starts_with("||||||| ") {
                part = 1;
            } else if lines[i] == "=======" {
                part = 2;
            } else {
                match part {
                    0 => ours.push(lines[i]),
                    1 => base.push(lines[i]),
                    _ => theirs.push(lines[i]),
                }
            }
            i += 1;
        }
        if i >= lines.len() || base.iter().any(|l| !l.trim().is_empty()) {
            return None;
        }
        out.extend(ours);
        out.extend(theirs);
        i += 1;
    }
    Some(out.join("\n"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Landed,
    Broken,
    Conflict,
    Rejected,
    Empty,
    Deferred,
    Partial,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Landed => "landed",
            Outcome::Broken => "broken",
            Outcome::Conflict => "conflict",
            Outcome::Rejected => "rejected",
            Outcome::Empty => "empty",
            Outcome::Deferred => "deferred",
            Outcome::Partial => "partial",
        }
    }
}

/// Why an integration failed, as the agent learns it: the functions to repair, and the files to re-read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Failure {
    pub symbols: Vec<String>,
    pub reread: Vec<String>,
}

/// From a landing result (`results[0]` of `mascc land --json`): its blocking findings and failed checks.
pub fn failure_from(res: Option<&Value>) -> Failure {
    let mut symbols = BTreeSet::new();
    let mut reread = BTreeSet::new();
    let Some(res) = res else { return Failure::default() };
    static SYM: OnceLock<Regex> = OnceLock::new();
    let sym = re(&SYM, r"^(\S+) \(([^)]*)\)$");
    for f in res["blocking"].as_array().into_iter().flatten() {
        let kind = f["kind"].as_str().unwrap_or("");
        if kind == "stale_read" || kind == "dirty_read" {
            if let Some(p) = f["path"].as_str().filter(|p| !p.is_empty()) {
                reread.insert(p.to_string());
            }
        }
        if kind == "read_version_mismatch" {
            if let Some(p) = f["defPath"].as_str().filter(|p| !p.is_empty()) {
                reread.insert(p.to_string());
            }
        }
        for s in f["symbols"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if let Some(c) = sym.captures(s) {
                if c[2].split('+').any(|x| x == "signature") {
                    symbols.insert(c[1].to_string());
                }
            }
        }
    }
    static ARITY: OnceLock<Regex> = OnceLock::new();
    let arity = re(&ARITY, r"\b(f\d+_\d+)\(\) (?:missing|takes)");
    for c in res["checks"].as_array().into_iter().flatten() {
        if c["ok"].as_bool() == Some(true) {
            continue;
        }
        for m in arity.captures_iter(c["output"].as_str().unwrap_or("")) {
            symbols.insert(m[1].to_string());
        }
    }
    Failure { symbols: symbols.into_iter().collect(), reread: reread.into_iter().collect() }
}

/// `${a}` of a JavaScript string-or-null.
fn js_str(s: &Option<String>) -> String {
    s.clone().unwrap_or_else(|| "null".into())
}

/// Integrate a finished agent's branch.
fn integrate(run: &mut Run, a: &mut Agent) -> (Outcome, Failure) {
    let gone = a.prune_subsumed(&run.target.clone());
    if !gone.is_empty() {
        run.res.subsumed += gone.len() as u64;
        run.res.log.push(format!("{}: [{}] already on main after a rebase (subsumed)", a.branch, task_list(&gone)));
    }
    let n = a.units().len() as u64;
    let label = a.label();
    if !a.commit(&run.target.clone()) {
        if a.recoveries > 0 {
            run.res.subsumed += n;
        }
        run.res.log.push(format!("{label}: empty{}", if a.recoveries > 0 { " — already on main after rebase (subsumed)" } else { "" }));
        return (Outcome::Empty, Failure::default());
    }
    let t0 = Instant::now();
    let mut outcome;
    let mut failure = Failure::default();
    let mut partial_kept: Vec<Task> = Vec::new();
    let mut reason: Option<String> = None;
    let c = run.cfg.condition.clone();
    if c.si_gate || c.ci_checks {
        let target = run.target.clone();
        let mut args = vec!["land", "--json", "--target", &target];
        if a.no_defer {
            args.push("--no-defer");
        }
        let r = run.cli(&args, &a.wt);
        a.no_defer = false;
        let parsed: Option<Value> = if r.stdout.is_empty() {
            None
        } else {
            Some(serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("land --json: {e}: {}", r.stdout)))
        };
        let res = parsed.as_ref().map(|p| &p["results"][0]).filter(|v| !v.is_null());
        let result = res.and_then(|v| v["result"].as_str());
        let res_reason = res.and_then(|v| v["reason"].as_str()).map(String::from);
        outcome = match result {
            Some("landed") => Outcome::Landed,
            Some("deferred") => Outcome::Deferred,
            Some("partial") => Outcome::Partial,
            _ if res_reason.as_deref().is_some_and(|r| r.starts_with("textual conflict")) => Outcome::Conflict,
            _ => Outcome::Rejected,
        };
        if outcome != Outcome::Landed && outcome != Outcome::Deferred {
            failure = failure_from(res);
        }
        let res_v = res.cloned().unwrap_or(Value::Null);
        if outcome == Outcome::Partial {
            static R: OnceLock<Regex> = OnceLock::new();
            let r = re(&R, r"^task (\d+):");
            let ids: HashSet<usize> = res_v["landedCheckpoints"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter_map(|cm| r.captures(&git(&a.wt, &["log", "-1", "--format=%s", cm])).and_then(|c| c[1].parse().ok()))
                .collect();
            let (kept, held): (Vec<Task>, Vec<Task>) = a.batch.drain(..).partition(|t| ids.contains(&t.id));
            partial_kept = kept;
            a.batch = held;
            let whys: Vec<String> = res_v["held"].as_array().into_iter().flatten().map(|h| h["why"].as_str().unwrap_or("undefined").to_string()).collect();
            reason = Some(format!(
                "{} [kept {}; held {}]",
                js_str(&res_reason),
                partial_kept.iter().map(|t| format!("t{}", t.id)).collect::<Vec<_>>().join(", "),
                whys.join("; ")
            ));
        }
        let reserved: Vec<String> = res_v["reserved"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        if !reserved.is_empty() {
            run.res.reservations += 1;
        }
        if outcome != Outcome::Partial {
            reason = match (&res, &res_reason) {
                (_, Some(r)) => Some(r.clone()),
                (Some(_), None) => None,
                (None, None) => Some(format!("land failed: {}", r.stderr.trim().split('\n').next_back().unwrap_or(""))),
            };
        }
        let blocking = res_v["blocking"].as_array().cloned().unwrap_or_default();
        if !blocking.is_empty() {
            let parts: Vec<String> = blocking
                .iter()
                .map(|f| {
                    let syms: Vec<&str> = f["symbols"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let kind = f["kind"].as_str().unwrap_or("undefined");
                    if syms.is_empty() {
                        kind.to_string()
                    } else {
                        format!("{kind} {}", syms.join(","))
                    }
                })
                .collect();
            reason = Some(format!("{} [{}]", js_str(&reason), parts.join("; ")));
        }
        if !reserved.is_empty() {
            reason = Some(format!("{} (reserved: {})", js_str(&reason), reserved.join(", ")));
        }
    } else {
        if a.sandbox.is_some() {
            // A sandbox's branch reaches the main checkout only through the gateway: the agent pushes it to the shared
            // remote, and the main checkout's repository fetches it from there.
            let refspec = format!("+HEAD:refs/heads/{}", a.branch);
            git_ok(&a.wt, &["push", "-q", "--no-verify", "origin", &refspec]);
            let remote = run.sandbox_remote().unwrap_or_default();
            let spec = format!("+refs/heads/{0}:refs/heads/{0}", a.branch);
            git_ok(&run.main, &["fetch", "-q", "--no-tags", &remote, &spec]);
        } else if a.clone {
            // A plain-git integration of a clone's branch: the clone publishes its commit first (as its hook does after
            // the agent's commit), and the main checkout's repository takes the branch in from there.
            let wt = a.wt.clone();
            run.cli(&["workspace", "publish"], &wt);
        }
        outcome = if git_ok(&run.main, &["merge", "-q", "--no-ff", "--no-edit", &a.branch]) { Outcome::Landed } else { Outcome::Conflict };
        if let (Outcome::Landed, Some(remote)) = (outcome, run.sandbox_remote()) {
            // The sandboxes see main only on the shared remote: the merge job pushes it there.
            git_ok(&run.main, &["push", "-q", "--no-verify", &remote, "refs/heads/main:refs/heads/main"]);
        }
        if outcome == Outcome::Conflict {
            git_ok(&run.main, &["merge", "--abort"]);
        }
    }
    run.res.integration_ms += ms_since(t0);
    let mut what = outcome.as_str().to_string();
    if outcome == Outcome::Deferred {
        run.res.deferrals += 1;
        a.waiting = true;
        a.wait_epoch = run.land_epoch;
        if a.wait_since.is_none() {
            a.wait_since = Some(run.res.steps);
        }
    } else if let Some(since) = a.wait_since.take() {
        run.res.stall_steps += run.res.steps - since;
    }
    // --delay: a caller whose target's signature a peer changed before it integrated, and whether it had adapted.
    if outcome != Outcome::Deferred && a.task.kind == TaskKind::Caller && run.sig_at.contains_key(&a.task.target) {
        if let Some(x) = run.res.exposed.as_mut() {
            *x += 1;
        }
        if let (true, Some(x)) = (a.adapted, run.res.adapted.as_mut()) {
            *x += 1;
        }
    }
    let branch = a.branch.clone();
    // A workload of features and disruptors: a gated rejection is probed (the branch merged onto main as it was, the
    // oracle run), off the clock.
    if outcome == Outcome::Rejected && run.res.rejections_probed.is_some() && a.sandbox.is_none() {
        let wt = a.wt.clone();
        if let Some(pass) = run.measure(|r| probe_rejection(r, &wt)) {
            *run.res.rejections_probed.get_or_insert(0) += 1;
            if pass {
                *run.res.rejections_would_pass.get_or_insert(0) += 1;
            }
        }
    }
    let first_of_pair = outcome != Outcome::Deferred && !run.integrated_once.contains(&a.task.id) && run.pairs.iter().any(|p| p.feature == a.task.id);
    if outcome != Outcome::Deferred {
        run.integrated_once.insert(a.task.id);
    }
    if outcome == Outcome::Landed {
        run.land_epoch += 1;
        run.res.integrated += n;
        run.res.landings += 1;
        let green = run.measure(|r| r.oracle(None).0);
        if first_of_pair {
            record_first_integration(run, &a.task, Some(green));
        }
        if green {
            run.res.correct += n;
            run.landed.insert(a.task.id);
            run.res.until_all_correct_s = run.sim_seconds();
        } else {
            what = "landed BROKEN".into();
            outcome = Outcome::Broken;
            run.res.broken += n;
            broken_after(run, &branch, n);
        }
    } else if outcome == Outcome::Partial {
        run.land_epoch += 1;
        run.res.partials += 1;
        run.res.landings += 1;
        run.res.rejections += 1;
        let k = partial_kept.len() as u64;
        run.res.integrated += k;
        run.res.kept_by_partial += k;
        let green = run.measure(|r| r.oracle(None).0);
        if green {
            run.res.correct += k;
            run.res.until_all_correct_s = run.sim_seconds();
        } else {
            what = "partial BROKEN".into();
            run.res.broken += k;
            broken_after(run, &branch, k);
        }
    } else if outcome == Outcome::Conflict {
        run.res.conflicts += 1;
    } else if outcome == Outcome::Rejected {
        run.res.rejections += 1;
    }
    if first_of_pair && outcome != Outcome::Landed {
        record_first_integration(run, &a.task, if outcome == Outcome::Empty { None } else { Some(false) });
    }
    run.res.log.push(format!("{label}: {what}{}", reason.map(|r| format!(" — {r}")).unwrap_or_default()));
    (outcome, failure)
}

/// A pair's feature integrates for the first time: was its disruptor's change on main (disruptor-first), and did the
/// integration land correctly (`ok`; None: nothing to integrate)?
fn record_first_integration(run: &mut Run, task: &Task, ok: Option<bool>) {
    let landed = run.landed.clone();
    for p in run
        .res
        .pairs
        .iter_mut()
        .flatten()
        .filter(|p| p.feature == task.id)
    {
        let first = landed.contains(&p.disruptor);
        p.order = Some(
            if first {
                "disruptor-first"
            } else {
                "feature-first"
            }
            .into(),
        );
        p.adapted = if first { ok } else { None };
    }
}

/// Would this rejected branch (the workspace's HEAD) have passed the oracle, merged onto main as it is? None: it does
/// not merge cleanly.
fn probe_rejection(run: &Run, wt: &Path) -> Option<bool> {
    let head = git(wt, &["rev-parse", "HEAD"]);
    if !git_ok(
        &run.main,
        &["cat-file", "-e", &format!("{head}^{{commit}}")],
    ) && !git_ok(
        &run.main,
        &[
            "fetch",
            "-q",
            "--no-tags",
            "--no-write-fetch-head",
            &wt.to_string_lossy(),
            &format!("+HEAD:refs/probes/sim/{head}"),
        ],
    ) {
        return None;
    }
    let dir = run
        .root
        .join(format!("probe-{}", &head[..12.min(head.len())]));
    let d = dir.to_string_lossy().into_owned();
    git(
        &run.main,
        &["worktree", "add", "-q", "--detach", &d, &run.target],
    );
    let r = git_ok(&dir, &["merge", "-q", "--no-edit", &head]).then(|| run.oracle(Some(&dir)).0);
    git_ok(&run.main, &["worktree", "remove", "--force", &d]);
    r
}

/// After a landing broke main: did the visible suite pass, does the read-version checker flag it; then revert it.
fn broken_after(run: &mut Run, branch: &str, n: u64) {
    if run.measure(|r| r.visible(None).0) {
        run.res.broken_passed_visible += n;
    }
    if run.cfg.read_version {
        run.measure(|r| read_version_flags(r, branch));
    }
    run.measure(|r| r.revert_main("HEAD~1"));
}

/// A read-only connection to the run's state.db that waits for a writer (bench/state-db.ts).
fn open_state_db(state_dir: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open_with_flags(state_dir.join("state.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).expect("state.db");
    db.busy_timeout(std::time::Duration::from_millis(10_000)).expect("busy timeout");
    db
}

/// The automatic syncs the coordinator recorded: merges (`auto`), and the skips by reason, once per work and target
/// tip (the live bench's `sync`).
pub fn mascc_syncs(db: &rusqlite::Connection) -> Value {
    let auto: i64 = db
        .query_row("SELECT COUNT(*) FROM txn_event WHERE kind = 'refresh' AND json_extract(detail_json, '$.origin') = 'mascc'", [], |r| r.get(0))
        .unwrap_or(0);
    let mut skipped = Map::new();
    let mut st = db
        .prepare(
            "SELECT json_extract(detail_json, '$.reason'), json_extract(detail_json, '$.detail'),
                    COUNT(DISTINCT txn_id || ':' || COALESCE(json_extract(detail_json, '$.tip'), ''))
             FROM txn_event WHERE kind = 'refresh_skip' GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .expect("SQL");
    let rows = st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?))).expect("query");
    for (reason, detail, n) in rows.filter_map(Result::ok) {
        let key = crate::live_report::skip_key(reason.as_deref().unwrap_or("null"), detail.as_deref());
        let m = skipped.get(&key).and_then(Value::as_i64).unwrap_or(0) + n;
        skipped.insert(key, json!(m));
    }
    json!({ "auto": auto, "skipped": skipped })
}

fn rows_json(db: &rusqlite::Connection, sql: &str) -> Value {
    let mut st = db.prepare(sql).expect("SQL");
    let cols: Vec<String> = st.column_names().map(|c: &str| c.to_string()).collect();
    let rows = st
        .query_map([], |row| {
            let mut m = Map::new();
            for (i, c) in cols.iter().enumerate() {
                use rusqlite::types::ValueRef;
                let v = match row.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => Value::from(n),
                    ValueRef::Real(f) => mascc_stig_core::json::num(f),
                    ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
                    ValueRef::Blob(b) => Value::from(b.to_vec()),
                };
                m.insert(c.clone(), v);
            }
            Ok(Value::Object(m))
        })
        .expect("query")
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    Value::from(rows)
}

/// Ground truth for the read-version checker: does it flag the landing that just broke main (before it's reverted)?
fn read_version_flags(run: &mut Run, branch: &str) {
    let r = run.cli(&["history", "--json", "--committed", "--granularity", "range", "--reads", "read-set"], &run.main);
    if r.code != 0 {
        return;
    }
    let db = open_state_db(&run.state_dir());
    let ids: HashSet<i64> = {
        let mut st = db.prepare("SELECT id FROM txn WHERE branch = ?").expect("SQL");
        st.query_map([branch], |row| row.get::<_, i64>(0)).expect("query").filter_map(Result::ok).collect()
    };
    let history: Value = serde_json::from_str(&r.stdout).expect("history --json");
    let violations = history["readVersion"]["violations"].as_array().cloned().unwrap_or_default();
    run.res.broken_checked += 1;
    if violations.iter().any(|x| x["txnId"].as_i64().is_some_and(|id| ids.contains(&id))) {
        run.res.broken_flagged += 1;
        return;
    }
    run.res.log.push(format!("{branch}: broke main but the resting checker found no violation"));
    if std::env::var_os("MASCC_BENCH_DUMP_MISSES").is_some() {
        let wt = run.root.join(format!("wt-{branch}"));
        let out = |cwd: &Path, args: &[&str]| {
            Command::new("git").args(args).current_dir(cwd).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
        };
        let dump = json!({
            "branch": branch, "history": history, "txns": rows_json(&db, "SELECT * FROM txn"), "events": rows_json(&db, "SELECT * FROM txn_event"),
            // A clone's branch and its reflog are its own (a worktree's are the main checkout's).
            "reflog": out(if wt.join(".git").is_dir() { &wt } else { &run.main }, &["reflog", "show", "--date=unix", "--format=%H %gd %gs", &format!("refs/heads/{branch}")]),
            "status": out(&wt, &["status", "--porcelain", "--untracked-files=normal"]),
        });
        let _ = fs::write(format!("{}-miss-{}.json", run.root.display(), run.res.broken_checked), mascc_stig_core::json::pretty(&dump));
    }
    if std::env::var_os("MASCC_BENCH_STOP_ON_MISS").is_some() {
        panic!("stopped at the miss; repository left at {}", run.root.display());
    }
}

/// The next agent to run (an index into `active`): one that can make progress, else (everyone waits for a deferred
/// landing) the longest waiter, which lands with --no-defer.
fn pick(run: &mut Run, active: &mut [Agent]) -> usize {
    let epoch = run.land_epoch;
    let ready = |x: &Agent| !x.waiting || x.wait_epoch != epoch;
    let runnable: Vec<usize> = (0..active.len()).filter(|&i| !active[i].blocked && ready(&active[i])).collect();
    let pool = if runnable.is_empty() { (0..active.len()).filter(|&i| ready(&active[i])).collect() } else { runnable };
    if !pool.is_empty() {
        return pool[(run.rand.next() * pool.len() as f64).floor() as usize];
    }
    let w = (0..active.len()).min_by_key(|&i| active[i].wait_since.unwrap_or(0)).expect("an active agent");
    run.res.wait_breaks += 1;
    run.res.log.push(format!("{}: every agent is waiting; forcing a landing without deferral", active[w].branch));
    active[w].no_defer = true;
    w
}

fn recovery_note(strategy: Recovery, failure: &Failure) -> String {
    if strategy != Recovery::Repair {
        return String::new();
    }
    let fix = if failure.symbols.is_empty() { "nothing named".to_string() } else { failure.symbols.join(", ") };
    let reread = if failure.reread.is_empty() { String::new() } else { format!("; re-read {}", failure.reread.join(", ")) };
    format!(" (fix {fix}{reread})")
}

/// One workspace per task (attempt), removed after it lands or is given up.
fn run_per_task(run: &mut Run, tasks: &[Task]) {
    let mut inner = PerTask::new(tasks);
    while inner.tick(run) {}
}

/// The per-task loop, one turn at a time (`--workload branches` interleaves several people's). Each queued task
/// carries its attempt and whether it is an outer repair (`plan_fix`).
pub struct PerTask {
    queue: std::collections::VecDeque<(Task, u32, Option<Vec<Task>>)>,
    active: Vec<Agent>,
    fixing: HashMap<usize, Vec<Task>>,
}

impl PerTask {
    pub fn new(tasks: &[Task]) -> PerTask {
        PerTask { queue: tasks.iter().map(|t| (t.clone(), 0, None)).collect(), active: Vec::new(), fixing: HashMap::new() }
    }

    /// Queue an outer repair of `task` (attempt `attempt`), and of the tasks in `also` by the same agent.
    pub fn push_fix(&mut self, task: Task, attempt: u32, also: Vec<Task>) {
        self.queue.push_back((task, attempt, Some(also)));
    }

    pub fn idle(&self) -> bool {
        self.queue.is_empty() && self.active.is_empty()
    }

    fn start(&mut self, run: &mut Run, t: Task, at: u32, fix: Option<Vec<Task>>) -> Agent {
        let mut a = Agent::new(run, t, at, None);
        if let Some(also) = &fix {
            a.plan_fix(also);
            self.fixing.insert(a.task.id, also.clone());
        }
        a
    }

    /// One turn: start agents into free slots, then one step of one agent, or its integration. false: nothing left.
    pub fn tick(&mut self, run: &mut Run) -> bool {
        if self.idle() {
            return false;
        }
        let strategy = run.cfg.recovery.unwrap_or_default();
        let max = run.cfg.max_recoveries.unwrap_or(MAX_RECOVERIES);
        let agents = run.cfg.agents;
        while self.active.len() < agents {
            let Some((t, at, fix)) = self.queue.pop_front() else { break };
            let a = self.start(run, t, at, fix);
            self.active.push(a);
        }
        let epoch = run.land_epoch;
        if !self.queue.is_empty() && !self.active.is_empty() && self.active.iter().all(|x| x.waiting && x.wait_epoch == epoch) {
            let (t, at, fix) = self.queue.pop_front().expect("queued work");
            run.res.slot_borrows += 1;
            run.res.log.push(format!("t{}: started in a borrowed slot (every agent is waiting)", t.id));
            let a = self.start(run, t, at, fix);
            self.active.push(a);
        }
        let i = pick(run, &mut self.active);
        if self.active[i].waiting {
            self.active[i].waiting = false;
        } else {
            self.active[i].step(run);
            if !self.active[i].done {
                return true;
            }
        }
        let mut a = self.active.remove(i);
        let fix = self.fixing.get(&a.task.id).cloned();
        if a.degraded {
            if let Some(r) = run.res.recoveries.iter_mut().rev().find(|r| r.task == a.task.id) {
                r.degraded = true;
            }
            run.res.log.push(format!("{}: rebase could not be applied, redo", a.branch));
            a.remove(run, None);
            self.queue.push_front((a.task.clone(), a.recoveries, fix));
            return true;
        }
        let (outcome, failure) = integrate(run, &mut a);
        if outcome == Outcome::Deferred {
            self.active.push(a);
            return true;
        }
        if outcome != Outcome::Rejected && outcome != Outcome::Conflict {
            self.fixing.remove(&a.task.id);
            a.remove(run, (outcome == Outcome::Empty).then_some("nothing to land"));
            return true;
        }
        if a.recoveries >= max {
            self.fixing.remove(&a.task.id);
            run.res.rejected += 1;
            a.remove(run, Some("given up"));
            return true;
        }
        run.res.retries += 1;
        run.res.recoveries.push(RecoveryRec { task: a.task.id, strategy, degraded: false, share: None });
        run.res.log.push(format!("{}: recover by {}{}", a.branch, strategy.as_str(), recovery_note(strategy, &failure)));
        if strategy == Recovery::Redo {
            a.recoveries += 1;
            a.remove(run, None);
            self.queue.push_front((a.task.clone(), a.recoveries, fix));
        } else {
            a.recover(strategy, &failure);
            self.active.push(a);
        }
        true
    }
}

struct LongState {
    queue: std::collections::VecDeque<(Task, u32)>,
    tries: HashMap<usize, u32>,
}

impl LongState {
    /// Give the worker its next task, or retire it (true) when the queue is empty.
    fn advance(&mut self, run: &mut Run, a: &mut Agent) -> bool {
        if let Some((t, at)) = self.queue.pop_front() {
            a.start_task(run, t, at);
            return false;
        }
        a.remove(run, None);
        true
    }

    fn requeue(&mut self, batch: &[Task]) {
        for t in batch.iter().rev() {
            self.queue.push_front((t.clone(), self.tries.get(&t.id).copied().unwrap_or(0)));
        }
    }

    fn land(&mut self, run: &mut Run, a: &mut Agent) -> bool {
        let gated = run.cfg.condition.si_gate || run.cfg.condition.ci_checks;
        let strategy = run.cfg.recovery.unwrap_or_default();
        let max = run.cfg.max_recoveries.unwrap_or(MAX_RECOVERIES);
        let (outcome, failure) = integrate(run, a);
        let batch = a.batch.clone();
        match outcome {
            Outcome::Deferred => return false,
            Outcome::Landed => {
                if !gated {
                    run.cli(&["prepare"], &a.wt);
                }
                a.batch.clear();
                return self.advance(run, a);
            }
            Outcome::Empty => {
                a.batch.clear();
                return self.advance(run, a);
            }
            Outcome::Broken => {
                a.discard(run, "landed broken, reverted");
                return self.advance(run, a);
            }
            _ => {}
        }
        for t in &batch {
            *self.tries.entry(t.id).or_insert(0) += 1;
        }
        if batch.iter().any(|t| self.tries[&t.id] > max) {
            run.res.rejected += batch.len() as u64;
            run.res.log.push(format!("{}: gave up [{}]", a.branch, batch.iter().map(|t| format!("t{}", t.id)).collect::<Vec<_>>().join(", ")));
            a.discard(run, "given up");
            return self.advance(run, a);
        }
        run.res.retries += batch.len() as u64;
        run.res.log.push(format!("{}: recover by {}{}", a.branch, strategy.as_str(), recovery_note(strategy, &failure)));
        if strategy == Recovery::Redo {
            for t in &batch {
                run.res.recoveries.push(RecoveryRec { task: t.id, strategy, degraded: false, share: None });
            }
            a.discard(run, "redo");
            self.requeue(&batch);
            return self.advance(run, a);
        }
        for t in &batch {
            run.res.recoveries.push(RecoveryRec { task: t.id, strategy, degraded: false, share: Some(1.0 / batch.len() as f64) });
        }
        a.recover(strategy, &failure);
        false
    }
}

/// Long-lived agents: `cfg.agents` workers, each with one workspace and branch for the whole run.
fn run_long_lived(run: &mut Run, tasks: &[Task]) {
    let life = run.cfg.lifetime.clone().expect("long-lived");
    let mut st = LongState { queue: tasks.iter().map(|t| (t.clone(), 0)).collect(), tries: HashMap::new() };
    let mut active: Vec<Agent> = Vec::new();
    for w in 0..run.cfg.agents {
        let Some((t, at)) = st.queue.pop_front() else { break };
        let a = Agent::new(run, t, at, Some(w));
        active.push(a);
    }
    while !active.is_empty() {
        let i = pick(run, &mut active);
        let retired;
        if active[i].waiting {
            active[i].waiting = false;
            if st.land(run, &mut active[i]) {
                active.remove(i);
            }
            continue;
        }
        active[i].step(run);
        if !active[i].done {
            continue;
        }
        let a = &mut active[i];
        if a.degraded {
            let ids: Vec<usize> = a.batch.iter().map(|t| t.id).collect();
            for id in ids {
                if let Some(r) = run.res.recoveries.iter_mut().rev().find(|r| r.task == id) {
                    r.degraded = true;
                }
            }
            run.res.log.push(format!("{}: rebase could not be applied, redo", a.branch));
            let batch = a.batch.clone();
            a.discard(run, "redo");
            st.requeue(&batch);
            retired = st.advance(run, a);
        } else if a.recovering {
            retired = st.land(run, a);
        } else {
            if !a.commit_task() {
                run.res.log.push(format!("{}: t{} ({} {}) changed nothing", a.branch, a.task.id, a.task.kind.as_str(), a.task.target));
            }
            if !a.batch.is_empty() && (a.batch.len() >= life.land_every || st.queue.is_empty()) {
                retired = st.land(run, a);
            } else {
                retired = st.advance(run, a);
            }
        }
        if retired {
            active.remove(i);
        }
    }
}

fn history(run: &Run, args: &[&str]) -> Result<Option<Value>, String> {
    let mut full = vec!["history", "--json"];
    full.extend_from_slice(args);
    let r = run.cli(&full, &run.main);
    if r.code != 0 {
        return Ok(None);
    }
    serde_json::from_str(&r.stdout).map(Some).map_err(|e| format!("history {}: {e}", args.join(" ")))
}

fn stats(reports: Option<Value>) -> Vec<BoundaryStats> {
    let Some(Value::Array(rs)) = reports else { return Vec::new() };
    rs.iter()
        .map(|r| {
            let txns = r["transactions"].as_array().cloned().unwrap_or_default();
            let n = txns.len() as f64;
            let calls: f64 = txns.iter().map(|t| t["calls"].as_f64().unwrap_or(0.0)).sum();
            let c = &r["counts"];
            BoundaryStats {
                policy: r["policy"].as_str().unwrap_or("").into(),
                transactions: n,
                calls_per_txn: if n > 0.0 { calls / n } else { 0.0 },
                g0: c["G0"].as_f64().unwrap_or(0.0),
                g1c: c["G1c"].as_f64().unwrap_or(0.0),
                g_single: c["G-single"].as_f64().unwrap_or(0.0),
                g2: c["G2"].as_f64().unwrap_or(0.0),
                verdict: r["verdict"].as_str().unwrap_or("").into(),
                dirty_reads: Some(r["dirtyReads"].as_f64().unwrap_or(0.0)),
            }
        })
        .collect()
}

fn verdict(v: &Option<Value>) -> Option<String> {
    v.as_ref().and_then(|v| v["verdict"].as_str()).map(String::from)
}

/// One simulated run.
pub fn simulate(cfg: &RunConfig) -> Result<RunResult, String> {
    let (wl, pairs) = match &cfg.variant {
        Some((v, long)) => {
            if cfg.lifetime.is_some() {
                return Err(format!("--workload {} runs one workspace per task: not with --long-lived", v.as_str()));
            }
            let w = v.generate(&cfg.workload, long)?;
            (w.workload, w.pairs)
        }
        None => (generate(&cfg.workload)?, Vec::new()),
    };
    let mut cfg = cfg.clone();
    if cfg.variant.is_some() {
        cfg.workload = WorkloadParams { seed: cfg.workload.seed, skew: cfg.workload.skew, ..wl.params.clone() };
    }
    let cfg = &cfg;
    let mut run = Run::new(cfg.clone());
    if cfg.variant.is_some() {
        run.res.pairs = Some(
            pairs
                .iter()
                .map(|p| PairRec { disruptor: p.disruptor, feature: p.feature, target: p.helper.clone(), change: p.change.as_str().into(), revised: p.revised, ..PairRec::default() })
                .collect(),
        );
        run.pairs = pairs;
    }
    let t0 = Instant::now();
    run.setup(&wl.files, &wl.harness, true);
    if let Err(e) = run.check_policy() {
        let _ = fs::remove_dir_all(&run.root);
        return Err(e);
    }
    if cfg.lifetime.is_some() {
        run_long_lived(&mut run, &wl.tasks);
    } else {
        run_per_task(&mut run, &wl.tasks);
    }
    run.res.wall_ms = ms_since(t0) - run.measured_ms();
    run.res.useful_per_sec = run.res.correct as f64 / (run.res.wall_ms / 1000.0).max(0.001);
    run.res.final_green = run.oracle(None).0;
    if run.res.correct < run.res.tasks as u64 {
        run.res.until_all_correct_s = None;
    }
    let gated = cfg.condition.si_gate || cfg.condition.ci_checks;
    run.res.attempted_verdict = verdict(&history(&run, &["--granularity", "range"])?);
    run.res.committed_verdict = if gated { verdict(&history(&run, &["--committed", "--granularity", "range"])?) } else { None };
    if gated {
        let pr = history(&run, &["--committed", "--granularity", "range", "--reads", "read-committed"])?;
        run.res.committed_verdict_read_committed = verdict(&pr);
        run.res.dirty_reads = pr.as_ref().and_then(|p| p["dirtyReads"].as_f64()).unwrap_or(0.0);
    }
    if cfg.read_version {
        let rb = history(&run, &["--committed", "--granularity", "range", "--reads", "read-set"])?;
        let rc = history(&run, &["--committed", "--granularity", "range", "--reads", "read-set", "--txn-policy", "checkpoint"])?;
        let count = |v: &Option<Value>| v.as_ref().and_then(|v| v["readVersion"]["violations"].as_array().map(|a| a.len() as u64)).unwrap_or(0);
        run.res.committed_verdict_read_set = verdict(&rb);
        run.res.read_version_violations = count(&rb);
        run.res.read_version_violations_checkpoint = count(&rc);
    }
    let compare: Vec<&str> = if cfg.read_version { vec![] } else { vec!["--policies", "branch,session,session-split,prompt,head-epoch"] };
    fn with<'a>(compare: &[&'a str], extra: &[&'a str]) -> Vec<&'a str> {
        compare.iter().chain(extra).copied().collect()
    }
    run.res.boundaries = Some(Boundaries {
        attempted: stats(history(&run, &with(&compare, &["--compare", "--granularity", "range"]))?),
        committed: stats(history(&run, &with(&compare, &["--compare", "--committed", "--granularity", "range"]))?),
        committed_per_read: Some(stats(history(&run, &with(&compare, &["--compare", "--committed", "--granularity", "range", "--reads", "read-committed"]))?)),
    });
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name = re(&NAME, r"(?i)[^a-z0-9]+").replace_all(&cfg.condition.name, "-").into_owned();
    run.finish_trace(
        &format!("sim-{name}-seed{}", mascc_stig_core::json::js_number(cfg.workload.seed)),
        &format!(
            "bench/sim.ts: condition {}, seed {}, {} tasks, {} agents, {}",
            cfg.condition.name,
            mascc_stig_core::json::js_number(cfg.workload.seed),
            cfg.workload.tasks,
            cfg.agents,
            if cfg.lifetime.is_some() { "long-lived" } else { "per-task" }
        ),
    )?;
    if cfg.condition.sync.as_deref() == Some("auto") {
        run.res.mascc_sync = Some(mascc_syncs(&open_state_db(&run.state_dir())));
    }
    if cfg.keep {
        run.res.repo = Some(run.root.to_string_lossy().into_owned());
    } else {
        let _ = fs::remove_dir_all(&run.root);
    }
    Ok(run.res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_add_conflicts_keep_both_sides() {
        let text = "a\n<<<<<<< HEAD\nours\n||||||| base\n=======\ntheirs\n>>>>>>> t1\nz\n";
        assert_eq!(resolve_add_add(text).unwrap(), "a\nours\ntheirs\nz\n");
        let modify = "<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> t1\n";
        assert_eq!(resolve_add_add(modify), None);
        assert_eq!(resolve_add_add("<<<<<<< HEAD\nours\n"), None);
    }

    #[test]
    fn calls_but_not_the_definition_are_replaced() {
        let text = "def f3_1(x):\n    return m3.f3_1(x) + f3_1(y) + af3_1(z)\n";
        let out = replace_calls(text, "3", "f3_1", |_, f, args| format!("{f}({args}, 1)"));
        assert_eq!(out, "def f3_1(x):\n    return m3.f3_1(x, 1) + f3_1(y, 1) + af3_1(z)\n");
    }

    #[test]
    fn notices_announce_signatures_of_the_same_function() {
        let c = "- [high] `def f3_1(x):` → `def f3_1(x, p1):` and `def f2_0(x)` → `def f2_1(x, y)` and `def f2_0(x)` → `def f2_0()`";
        assert_eq!(announced_signatures(c), vec![("f3_1".to_string(), 2), ("f2_0".to_string(), 0)]);
    }

    #[test]
    fn failures_name_signature_symbols_rereads_and_arity_errors() {
        let res = json!({
            "blocking": [
                { "kind": "write_skew", "symbols": ["f3_1 (signature)", "f2_0 (body)", "f1_1 (body+signature)"] },
                { "kind": "stale_read", "path": "pkg/m1.py" },
                { "kind": "read_version_mismatch", "defPath": "pkg/m3.py" },
            ],
            "checks": [{ "ok": false, "output": "TypeError: f0_2() missing 1 required positional argument" }, { "ok": true, "output": "f0_3() takes" }],
        });
        assert_eq!(
            failure_from(Some(&res)),
            Failure { symbols: vec!["f0_2".into(), "f1_1".into(), "f3_1".into()], reread: vec!["pkg/m1.py".into(), "pkg/m3.py".into()] }
        );
        assert_eq!(failure_from(None), Failure::default());
    }

    #[test]
    fn conditions() {
        assert_eq!(super::conditions().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["baseline", "warn", "check", "ci", "warn+check", "leases"]);
    }
}
