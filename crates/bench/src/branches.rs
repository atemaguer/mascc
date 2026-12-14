//! `--workload branches`: coordination between branches, the outer level (spec/cli.md "mascc branch"). Several simulated people
//! share one bare remote. Each has its own clone (and its own mascc state directory) and its own feature branch, and
//! runs an inner level of agents in worktrees whose work lands on that branch. The long workload's tasks are split
//! between the people so that every known pair crosses branches: a disruptor on one person's branch changes a helper
//! that a feature on another person's branch uses. Each person pushes the branch after its inner landings (or every
//! `push_every`), fetches the others every `fetch_every`, and when its inner work is done merges the branch into main
//! (the outer landing): in turn, as each becomes ready.
//!
//! Two conditions between branches (the inner level is the same in both, `--inner`, default `warn+check`):
//! - `git`: git only, today's practice. Fetches tell nobody anything; the branch is merged into main and post-merge
//!   CI (the hidden oracle) finds a broken main, which is reverted, and the person repairs the branch.
//! - `mascc`: mascc's branch coordination. `mascc branch publish` after each push, `mascc branch fetch` at each
//!   fetch (news about other branches reaches the inner agents at their next tool call), and the outer landing goes
//!   through `mascc branch check --target main`: a rejection is repaired without breaking main (and is probed: would
//!   it have passed?).
//!
//! The sim (`mascc-bench sim --workload branches`) runs scripted agents through the real mascc, interleaved in
//! rounds: in each round every person's inner level takes one turn. The live bench (`mascc-bench live --workload
//! branches`) runs real agents, one live inner level per person on its own thread (live.rs `live_run` on the
//! person's clone and branch), with pushes, fetches and the outer landing on the wall clock.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::sim::{git, git_ok, Condition, PairRec, PerTask, Reaction, Run, RunConfig};
use crate::workload::{generate_long, LongParams, Pair, Task, TaskKind, Variant, WorkloadParams};

/// The conditions between branches.
pub const OUTER_CONDITIONS: [&str; 2] = ["git", "mascc"];

/// The sizes of the branches workload when not given: two features and one disruptor per person (with two people).
pub const DEFAULT_BRANCHES: LongParams = LongParams { features: 4, feature_modules: 3, disruptors: 2, revise: None };

/// mascc's branch coordination, as the bench calls it (worker branch-coord; in each person's clone).
pub const BRANCH_PUBLISH: [&str; 3] = ["branch", "publish", "--json"];
pub const BRANCH_FETCH: [&str; 3] = ["branch", "fetch", "--json"];
pub const BRANCH_CHECK: [&str; 5] = ["branch", "check", "--target", "main", "--json"];

/// The person (from 0) whose branch a task is on: features in turn; each disruptor on the person after its feature's,
/// so that every known pair crosses branches.
pub fn person_of(task: &Task, pairs: &[Pair], people: usize) -> usize {
    match task.kind {
        TaskKind::Disruptor => pairs.iter().find(|p| p.disruptor == task.id).map(|p| (p.feature % people + 1) % people).unwrap_or(0),
        _ => task.id % people,
    }
}

pub fn branch_name(person: usize) -> String {
    format!("feature/p{person}")
}

/// Does the mascc executable `bin` have `mascc branch` (publish, fetch, check)? Asked in a scratch directory.
pub fn check_branch_command(bin: &Path) -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let out = Command::new(bin).args(["branch", "--help"]).current_dir(dir.path()).env("MASCC_HOME", dir.path()).env("MASCC_DAEMON", "off").stdin(Stdio::null()).output();
    let text = out.as_ref().map(|o| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))).unwrap_or_default();
    let ok = out.as_ref().is_ok_and(|o| o.status.success()) && ["publish", "fetch", "check"].iter().all(|c| text.contains(c));
    if ok {
        return Ok(());
    }
    Err(format!(
        "the condition mascc (between branches) needs `mascc branch publish|fetch|check` (branch coordination), and the mascc under test ({}) does not have it: {}. Build a mascc that has it, or run only --conditions git",
        bin.display(),
        text.lines().next().unwrap_or("no output").trim()
    ))
}

/// The settings of a branches run (sim and live).
#[derive(Debug, Clone)]
pub struct BranchesConfig {
    pub seed: f64,
    pub people: usize,
    /// `git` or `mascc`.
    pub outer: String,
    /// The inner level's condition (the same between conditions).
    pub inner: Condition,
    pub long: LongParams,
    /// Sim: rounds between fetches; live: seconds.
    pub fetch_every: f64,
    /// 0: push after each inner landing; else sim rounds / live seconds between pushes.
    pub push_every: f64,
    /// Outer landing attempts per branch before it is given up.
    pub max_outer: u32,
    pub bin: Option<PathBuf>,
    pub keep: bool,
}

/// One person: its inner level's run (its clone, store and agents), its branch and tasks, and its outer state.
struct Person {
    run: Run,
    inner: PerTask,
    branch: String,
    tasks: Vec<Task>,
    phase: Phase,
    attempts: u32,
    landings_pushed: u64,
    landed_round: Option<u64>,
    steps_at_first_outer: Option<u64>,
    fix_agents: u64,
    told_round: HashMap<usize, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Inner,
    Landed,
    GaveUp,
}

/// The goal check (goals.py) on a directory: task id → its change is there.
pub fn goals_on(harness_dir: &Path, dir: &Path) -> Map<String, Value> {
    Command::new("python3")
        .arg(harness_dir.join("goals.py"))
        .arg(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn all_goals(goals: &Map<String, Value>, ids: impl IntoIterator<Item = usize>) -> bool {
    ids.into_iter().all(|id| goals.get(&id.to_string()) == Some(&json!(true)))
}

/// The outer pairs: each known pair with the branches it crosses, filled in as the run goes.
fn pair_json(p: &Pair, people: usize, tasks: &[Task]) -> Map<String, Value> {
    let side = |id: usize| tasks.iter().find(|t| t.id == id).map(|t| branch_name(person_of(t, std::slice::from_ref(p), people))).unwrap_or_default();
    let mut m = Map::new();
    m.insert("disruptor".into(), json!(p.disruptor));
    m.insert("feature".into(), json!(p.feature));
    m.insert("helper".into(), json!(p.helper));
    m.insert("change".into(), json!(p.change.as_str()));
    m.insert("revised".into(), json!(p.revised));
    m.insert("disruptorBranch".into(), json!(side(p.disruptor)));
    m.insert("featureBranch".into(), json!(side(p.feature)));
    for k in ["told", "toldBeforeLanding"] {
        m.insert(k.into(), json!(false));
    }
    for k in ["toldAt", "featureLandedAt", "disruptorLandedAt", "order", "adapted"] {
        m.insert(k.into(), Value::Null);
    }
    m
}

/// A person's outer landing, as the host does it: main merged with the branch in the host's clone. Returns (merged
/// cleanly, the oracle passed, the goals of `ids` hold). The host's main is left merged (not pushed) when clean.
fn merge_on_host(host: &Path, harness: &Path, oracle: &dyn Fn(&Path) -> bool, branch: &str, ids: &[usize]) -> (bool, bool, bool) {
    git(host, &["fetch", "-q", "origin"]);
    git(host, &["checkout", "-q", "-B", "main", "origin/main"]);
    if !git_ok(host, &["merge", "-q", "--no-ff", "--no-edit", &format!("origin/{branch}")]) {
        git_ok(host, &["merge", "--abort"]);
        return (false, false, false);
    }
    let green = oracle(host);
    let goals = goals_on(harness, host);
    (true, green, all_goals(&goals, ids.iter().copied()))
}

/// One simulated branches run.
pub fn simulate_branches(cfg: &BranchesConfig) -> Result<Value, String> {
    if cfg.people < 2 {
        return Err(format!("--people must be 2 or more, got {}", cfg.people));
    }
    if !OUTER_CONDITIONS.contains(&cfg.outer.as_str()) {
        return Err(format!("unknown condition '{}' for --workload branches (known: {})", cfg.outer, OUTER_CONDITIONS.join(", ")));
    }
    let with_mascc = cfg.outer == "mascc";
    let bin = mascc_stig_core::home::resolve(&cfg.bin.clone().unwrap_or_else(crate::sim::default_bin));
    if with_mascc {
        check_branch_command(&bin)?;
    }
    let params = WorkloadParams::new(cfg.seed, 0.0);
    let wl = generate_long(&params, &cfg.long)?;
    let (tasks, pairs) = (wl.workload.tasks.clone(), wl.pairs.clone());
    let t0 = Instant::now();
    let root = fs::canonicalize(tempfile::Builder::new().prefix(&format!("mascc-bench-branches-{}-", cfg.outer)).tempdir().map_err(|e| e.to_string())?.keep()).map_err(|e| e.to_string())?;
    // The shared remote, from a first commit of the workload; the host's clone, where branches are merged into main.
    let seed_repo = root.join("seed");
    fs::create_dir(&seed_repo).map_err(|e| e.to_string())?;
    for (rel, content) in &wl.workload.files {
        let p = seed_repo.join(rel);
        fs::create_dir_all(p.parent().expect("a parent")).map_err(|e| e.to_string())?;
        fs::write(p, content).map_err(|e| e.to_string())?;
    }
    git(&seed_repo, &["init", "-q", "-b", "main"]);
    git(&seed_repo, &["add", "-A"]);
    git(&seed_repo, &["commit", "-q", "-m", "init"]);
    let remote = root.join("remote.git");
    git(&root, &["clone", "-q", "--bare", &seed_repo.to_string_lossy(), &remote.to_string_lossy()]);
    let host = root.join("host");
    git(&root, &["clone", "-q", &remote.to_string_lossy(), &host.to_string_lossy()]);

    let mut people: Vec<Person> = Vec::new();
    for n in 0..cfg.people {
        let mine: Vec<Task> = tasks.iter().filter(|t| person_of(t, &pairs, cfg.people) == n).cloned().collect();
        let mut rc = RunConfig::new(WorkloadParams { seed: cfg.seed, skew: 0.0, ..wl.workload.params.clone() }, cfg.inner.clone(), mine.len().max(1), Reaction::Adapt);
        rc.bin = Some(bin.clone());
        rc.variant = Some((Variant::Long, cfg.long.clone()));
        let mut run = Run::new(rc);
        let branch = branch_name(n);
        run.setup_person(&remote, &branch, &wl.workload.harness);
        run.res.pairs = Some(
            pairs
                .iter()
                .filter(|p| mine.iter().any(|t| t.id == p.feature))
                .map(|p| PairRec { disruptor: p.disruptor, feature: p.feature, target: p.helper.clone(), change: p.change.as_str().into(), revised: p.revised, ..PairRec::default() })
                .collect(),
        );
        let inner = PerTask::new(&mine);
        people.push(Person { run, inner, branch, tasks: mine, phase: Phase::Inner, attempts: 0, landings_pushed: 0, landed_round: None, steps_at_first_outer: None, fix_agents: 0, told_round: HashMap::new() });
    }
    let harness = people[0].run.harness_dir.clone();
    let mut out_pairs: Vec<Map<String, Value>> = pairs.iter().map(|p| pair_json(p, cfg.people, &tasks)).collect();
    let mut log: Vec<String> = Vec::new();
    let (mut broken_main, mut rejections, mut probed, mut would_pass, mut conflicts, mut outer_landings) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut pushes, mut fetches, mut news) = (0u64, 0u64, 0u64);
    let mut until_correct: Option<u64> = None;
    let mut landed_ids: Vec<usize> = Vec::new();
    let mut round: u64 = 0;
    const MAX_ROUNDS: u64 = 50_000;

    let publish = |p: &Person, with_mascc: bool| {
        git_ok(&p.run.main, &["push", "-q", "--no-verify", "origin", &p.branch]);
        if with_mascc {
            p.run.cli(&BRANCH_PUBLISH, &p.run.main);
        }
    };
    let fetch = |p: &Person, with_mascc: bool| -> u64 {
        git_ok(&p.run.main, &["fetch", "-q", "origin"]);
        if !with_mascc {
            return 0;
        }
        let r = p.run.cli(&BRANCH_FETCH, &p.run.main);
        serde_json::from_str::<Value>(&r.stdout).ok().and_then(|v| v["queued"].as_u64()).unwrap_or(0)
    };

    while people.iter().any(|p| p.phase == Phase::Inner) && round < MAX_ROUNDS {
        round += 1;
        for i in 0..people.len() {
            if people[i].phase != Phase::Inner {
                continue;
            }
            let busy = {
                let p = &mut people[i];
                p.inner.tick(&mut p.run)
            };
            // The disruptors' first changes are known to every person's harness (it records who was told about one).
            let changed: Vec<(String, f64)> = people[i].run.changed_at.iter().filter(|(k, _)| !people[i].run.foreign.contains(*k)).map(|(k, v)| (k.clone(), *v)).collect();
            for (k, v) in changed {
                for (j, q) in people.iter_mut().enumerate() {
                    if j != i && !q.run.changed_at.contains_key(&k) {
                        q.run.changed_at.insert(k.clone(), v);
                        q.run.foreign.insert(k.clone());
                    }
                }
            }
            {
                let p = &mut people[i];
                for pr in p.run.res.pairs.iter().flatten() {
                    if pr.told && !p.told_round.contains_key(&pr.feature) {
                        p.told_round.insert(pr.feature, round);
                    }
                }
            }
            let landings = people[i].run.res.landings;
            if cfg.push_every <= 0.0 && landings > people[i].landings_pushed {
                people[i].landings_pushed = landings;
                publish(&people[i], with_mascc);
                pushes += 1;
            }
            if busy {
                continue;
            }
            // The inner work is done: the outer landing, the branch into main.
            let p = &mut people[i];
            publish(p, with_mascc);
            pushes += 1;
            p.attempts += 1;
            if p.steps_at_first_outer.is_none() {
                p.steps_at_first_outer = Some(p.run.tool_calls());
            }
            let first = p.attempts == 1;
            let my_ids: Vec<usize> = p.tasks.iter().map(|t| t.id).collect();
            let mut ids = landed_ids.clone();
            ids.extend(&my_ids);
            let oracle = |d: &Path| p.run.oracle(Some(d)).0;
            let mut rejected = false;
            if with_mascc {
                git_ok(&p.run.main, &["fetch", "-q", "origin"]);
                p.run.cli(&BRANCH_FETCH, &p.run.main);
                let r = p.run.cli(&BRANCH_CHECK, &p.run.main);
                if r.code != 0 {
                    rejected = true;
                    rejections += 1;
                    let v: Value = serde_json::from_str(&r.stdout).unwrap_or(Value::Null);
                    let why: Vec<String> = v["findings"].as_array().into_iter().flatten().filter(|f| f["level"].as_str() != Some("warn")).map(|f| f["message"].as_str().unwrap_or("").to_string()).collect();
                    let (clean, green, goals) = merge_on_host(&host, &harness, &oracle, &p.branch, &ids);
                    if clean {
                        probed += 1;
                        if green && goals {
                            would_pass += 1;
                        }
                    }
                    git(&host, &["checkout", "-q", "-B", "main", "origin/main"]);
                    log.push(format!(
                        "round {round}: {} rejected by the outer check (exit {}): {}{}",
                        p.branch,
                        r.code,
                        if why.is_empty() { r.stderr.trim().lines().last().unwrap_or("").to_string() } else { why.join("; ") },
                        if clean { format!(" — probe: would {}", if green && goals { "have passed" } else { "have failed" }) } else { String::new() }
                    ));
                }
            }
            let mut landed = false;
            if !rejected {
                let (clean, green, goals) = merge_on_host(&host, &harness, &oracle, &p.branch, &ids);
                if !clean {
                    conflicts += 1;
                    log.push(format!("round {round}: {} conflicts with main", p.branch));
                } else if !green {
                    broken_main += 1;
                    log.push(format!("round {round}: {} merged into main BROKEN (post-merge CI), reverted", p.branch));
                    git(&host, &["checkout", "-q", "-B", "main", "origin/main"]);
                } else {
                    git(&host, &["push", "-q", "--no-verify", "origin", "main"]);
                    outer_landings += 1;
                    landed = true;
                    log.push(format!("round {round}: {} merged into main{}", p.branch, if goals { "" } else { " (some goals missing)" }));
                }
            }
            // The pairs this landing decides: the other side's branch is on main already.
            if first {
                let mine = &p.branch;
                for op in out_pairs.iter_mut() {
                    let (db, fb) = (op["disruptorBranch"].as_str().unwrap_or("").to_string(), op["featureBranch"].as_str().unwrap_or("").to_string());
                    let other = if &db == mine { fb.clone() } else if &fb == mine { db.clone() } else { continue };
                    let other_landed = landed_ids.iter().any(|id| tasks.iter().any(|t| t.id == *id && branch_name(person_of(t, &pairs, cfg.people)) == other));
                    if other_landed {
                        op.insert("order".into(), json!(if &fb == mine { "disruptor-first" } else { "feature-first" }));
                        op.insert("adapted".into(), json!(landed));
                    }
                }
            }
            if landed {
                p.phase = Phase::Landed;
                p.landed_round = Some(round);
                landed_ids.extend(&my_ids);
                for op in out_pairs.iter_mut() {
                    if op["featureBranch"].as_str() == Some(p.branch.as_str()) {
                        op.insert("featureLandedAt".into(), json!(round));
                    }
                    if op["disruptorBranch"].as_str() == Some(p.branch.as_str()) {
                        op.insert("disruptorLandedAt".into(), json!(round));
                    }
                }
                let goals = goals_on(&harness, &host);
                if all_goals(&goals, tasks.iter().map(|t| t.id)) && p.run.oracle(Some(&host)).0 {
                    until_correct = Some(round);
                }
                continue;
            }
            if p.attempts >= cfg.max_outer {
                p.phase = Phase::GaveUp;
                log.push(format!("round {round}: {} given up after {} outer attempts", p.branch, p.attempts));
                continue;
            }
            // Repair: bring main into the branch, then an agent per task fixes what main changed under it.
            git_ok(&p.run.main, &["fetch", "-q", "origin"]);
            if !git_ok(&p.run.main, &["merge", "-q", "--no-edit", "origin/main"]) {
                git_ok(&p.run.main, &["merge", "--abort"]);
                p.phase = Phase::GaveUp;
                log.push(format!("round {round}: {}: main does not merge into the branch; given up", p.branch));
                continue;
            }
            p.run.branch_suffix = format!("-fix{}", p.attempts);
            let fix: Vec<Task> = p.tasks.iter().filter(|t| matches!(t.kind, TaskKind::Feature | TaskKind::Disruptor)).cloned().collect();
            if let Some((t, also)) = fix.split_first() {
                p.inner.push_fix(t.clone(), 0, also.to_vec());
                p.fix_agents += 1;
            }
            log.push(format!("round {round}: {}: main merged into the branch; a repair agent fixes {}", p.branch, fix.iter().map(|t| format!("t{}", t.id)).collect::<Vec<_>>().join(", ")));
        }
        if cfg.push_every > 0.0 && round.is_multiple_of(cfg.push_every.max(1.0) as u64) {
            for p in people.iter().filter(|p| p.phase == Phase::Inner) {
                publish(p, with_mascc);
                pushes += 1;
            }
        }
        if round.is_multiple_of(cfg.fetch_every.max(1.0) as u64) {
            for p in people.iter().filter(|p| p.phase == Phase::Inner) {
                news += fetch(p, with_mascc);
                fetches += 1;
            }
        }
    }
    // Told before the feature's branch landed into main.
    for op in out_pairs.iter_mut() {
        let f = op["feature"].as_u64().unwrap_or(0) as usize;
        let told = people.iter().find_map(|p| p.told_round.get(&f).copied());
        if let Some(r) = told {
            op.insert("told".into(), json!(true));
            op.insert("toldAt".into(), json!(r));
            let before = op["featureLandedAt"].as_u64().is_none_or(|l| r < l);
            op.insert("toldBeforeLanding".into(), json!(before));
        }
    }
    git(&host, &["fetch", "-q", "origin"]);
    git(&host, &["checkout", "-q", "-B", "main", "origin/main"]);
    let final_green = people[0].run.oracle(Some(&host)).0;
    let final_goals = goals_on(&harness, &host);
    let all_correct = final_green && all_goals(&final_goals, tasks.iter().map(|t| t.id));
    let inner_steps: u64 = people.iter().map(|p| p.run.tool_calls()).sum();
    let fix_steps: u64 = people.iter().map(|p| p.steps_at_first_outer.map_or(0, |s| p.run.tool_calls() - s)).sum();
    let branches: Vec<Value> = people
        .iter()
        .map(|p| {
            json!({
                "branch": p.branch, "tasks": p.tasks.iter().map(|t| t.id).collect::<Vec<_>>(), "outerAttempts": p.attempts,
                "landedAt": p.landed_round, "gaveUp": p.phase == Phase::GaveUp, "fixAgents": p.fix_agents,
                "fixSteps": p.steps_at_first_outer.map_or(0, |s| p.run.tool_calls() - s), "steps": p.run.tool_calls(),
                "inner": { "landings": p.run.res.landings, "correct": p.run.res.correct, "broken": p.run.res.broken, "rejections": p.run.res.rejections,
                           "conflicts": p.run.res.conflicts, "retries": p.run.res.retries, "givenUp": p.run.res.rejected, "warnings": p.run.res.notices_delivered },
                "log": p.run.res.log,
            })
        })
        .collect();
    let rec = json!({
        "workload": "branches", "mode": "sim", "condition": cfg.outer, "inner": cfg.inner.name, "seed": cfg.seed, "people": cfg.people,
        "long": { "features": cfg.long.features, "featureModules": cfg.long.feature_modules, "disruptors": cfg.long.disruptors, "revise": cfg.long.revise },
        "fetchEvery": cfg.fetch_every, "pushEvery": cfg.push_every, "unit": "rounds",
        "allCorrect": all_correct, "untilAllCorrect": if all_correct { json!(until_correct) } else { Value::Null }, "rounds": round,
        "brokenMain": broken_main, "outerLandings": outer_landings, "outerRejections": rejections, "rejectionsProbed": probed, "rejectionsWouldPass": would_pass,
        "outerConflicts": conflicts, "pushes": pushes, "fetches": fetches, "newsQueued": news,
        "steps": inner_steps, "fixSteps": fix_steps, "fixAgents": people.iter().map(|p| p.fix_agents).sum::<u64>(),
        "pairs": out_pairs, "branches": branches, "log": log, "wallMs": t0.elapsed().as_millis() as u64,
        "repo": if cfg.keep { json!(root.to_string_lossy()) } else { Value::Null },
    });
    if !cfg.keep {
        for p in &people {
            let _ = fs::remove_dir_all(&p.run.root);
        }
        let _ = fs::remove_dir_all(&root);
    }
    Ok(rec)
}

/// The inner level's condition by name (the sim's conditions, and warn+sync).
pub fn inner_condition(name: &str) -> Result<Condition, String> {
    let mut all = crate::sim::conditions();
    all.push(crate::sim::warn_sync());
    all.into_iter().find(|c| c.name == name).ok_or_else(|| format!("unknown --inner condition '{name}' (known: baseline, warn, check, ci, warn+check, leases, warn+sync)"))
}

/// The sizes of a branches run: --features, --feature-modules, --disruptors, --revise over DEFAULT_BRANCHES.
pub fn sizes(given: &dyn Fn(&str) -> Option<String>) -> Result<LongParams, String> {
    let or = |k: &str, x: usize| given(k).map(|s| crate::run::js_number_of(&s) as usize).unwrap_or(x);
    let revise = given("revise").map(|s| crate::run::js_number_of(&s)).unwrap_or(0.0);
    if !(0.0..=1.0).contains(&revise) {
        return Err(format!("--revise must be a probability from 0 to 1, got {revise}"));
    }
    let d = DEFAULT_BRANCHES;
    Ok(LongParams { features: or("features", d.features), feature_modules: or("feature-modules", d.feature_modules), disruptors: or("disruptors", d.disruptors), revise: (revise > 0.0).then_some(revise) })
}

/// `mascc-bench sim --workload branches …`: the conditions (`git`, `mascc`) for each seed; runs.json, results.csv and
/// report.md with the table "between branches".
pub fn sim_main(given: &dyn Fn(&str) -> Option<String>, keep: bool) -> Result<(), String> {
    let num = |k: &str, d: f64| given(k).map(|s| crate::run::js_number_of(&s)).unwrap_or(d);
    let conds: Vec<String> = given("conditions").unwrap_or_else(|| OUTER_CONDITIONS.join(",")).split(',').map(|c| c.trim().to_string()).collect();
    for c in &conds {
        if !OUTER_CONDITIONS.contains(&c.as_str()) {
            return Err(format!("unknown condition '{c}' for --workload branches (known: {})", OUTER_CONDITIONS.join(", ")));
        }
    }
    let bin = given("bin").map(|b| mascc_stig_core::home::resolve(Path::new(&b)));
    if conds.iter().any(|c| c == "mascc") {
        check_branch_command(&bin.clone().unwrap_or_else(crate::sim::default_bin))?;
    }
    let inner = inner_condition(&given("inner").unwrap_or_else(|| "warn+check".into()))?;
    let long = sizes(given)?;
    let people = num("people", 2.0) as usize;
    let (fetch_every, push_every, max_outer) = (num("fetch-every", 10.0), num("push-every", 0.0), num("max-outer", 3.0) as u32);
    if !(fetch_every.is_finite() && fetch_every >= 1.0 && push_every.is_finite() && push_every >= 0.0) {
        return Err("--fetch-every must be 1 or more rounds, --push-every 0 (after each inner landing) or more".into());
    }
    let seed0 = num("seed", 1.0);
    let seeds: Vec<f64> = match given("seeds") {
        Some(s) => s.split(',').map(crate::run::js_number_of).collect(),
        None => (0..num("repeat", 1.0).max(1.0) as usize).map(|i| seed0 + i as f64).collect(),
    };
    let t0 = Instant::now();
    let mut runs: Vec<Value> = Vec::new();
    for &seed in &seeds {
        for c in &conds {
            let cfg = BranchesConfig { seed, people, outer: c.clone(), inner: inner.clone(), long: long.clone(), fetch_every, push_every, max_outer, bin: bin.clone(), keep };
            let r = simulate_branches(&cfg)?;
            eprintln!(
                "  {:<6} seed={}: all correct {}, broken main {}, outer rejections {} ({} would pass), told before landing {}/{}, fix steps {}, until correct {}{}",
                c,
                mascc_stig_core::json::js_number(seed),
                r["allCorrect"],
                r["brokenMain"],
                r["outerRejections"],
                r["rejectionsWouldPass"],
                r["pairs"].as_array().map_or(0, |ps| ps.iter().filter(|p| p["toldBeforeLanding"].as_bool() == Some(true)).count()),
                r["pairs"].as_array().map_or(0, Vec::len),
                r["fixSteps"],
                r["untilAllCorrect"],
                r["repo"].as_str().map(|p| format!(" {p}")).unwrap_or_default()
            );
            runs.push(r);
        }
    }
    let out = given("out").map(PathBuf::from).unwrap_or_else(|| {
        let ts = mascc_stig_core::clock::iso(mascc_stig_core::clock::wall_ms()).replace([':', '.'], "-");
        Path::new("bench").join("results").join(format!("{ts}-branches"))
    });
    fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let meta = format!(
        "# Branches (sim)\n\n- people: {people}\n- inner condition: {}\n- workload: {} features × {}, {} disruptors{}\n- fetch every {fetch_every} rounds; push {}\n- max outer attempts: {max_outer}\n- seeds: {}\n- total time: {}s\n",
        inner.name,
        long.features,
        long.feature_modules,
        long.disruptors,
        long.revise.map(|r| format!(", revise {r}")).unwrap_or_default(),
        if push_every > 0.0 { format!("every {push_every} rounds") } else { "after each inner landing".into() },
        seeds.iter().map(|s| mascc_stig_core::json::js_number(*s)).collect::<Vec<_>>().join(","),
        crate::run::to_fixed(t0.elapsed().as_secs_f64(), 0)
    );
    let md = meta + &markdown(&runs);
    fs::write(out.join("runs.json"), mascc_stig_core::json::pretty(&Value::from(runs.clone()))).map_err(|e| e.to_string())?;
    fs::write(out.join("results.csv"), to_csv(&runs)).map_err(|e| e.to_string())?;
    fs::write(out.join("report.md"), &md).map_err(|e| e.to_string())?;
    print!("{}", markdown(&runs));
    println!("\nwrote {}/{{results.csv,runs.json,report.md}}", out.display());
    Ok(())
}

// ---- Live: real agents, one inner level per person ----

/// A person's inner level in the live bench (LiveConfig.person): the shared remote, its branch, and where `live_run`
/// says its run directory, clone and store are once it has set them up (root, main checkout, MASCC_HOME).
#[derive(Debug, Clone)]
pub struct PersonSetup {
    pub remote: PathBuf,
    pub branch: String,
    pub dirs: std::sync::Arc<std::sync::Mutex<Option<(PathBuf, PathBuf, PathBuf)>>>,
}

/// Claude's extra tools for a person's agents: bringing main in from the remote.
pub const PERSON_TOOLS: [&str; 1] = ["Bash(git fetch:*)"];

/// A prompt of the long workload for an agent whose work lands on `target` (not main): the inner level's sentences
/// name the branch, and one more says how other people's work arrives. Unchanged for main.
pub fn for_target(text: &str, target: &str) -> String {
    if target == "main" {
        return text.to_string();
    }
    let t = text
        .replace("their work lands on the main branch", &format!("their work lands on the branch {target}"))
        .replace("If you learn that main has changed", &format!("If you learn that {target} has changed"))
        .replace("bring main into this directory with `git merge --autostash main`", &format!("bring {target} into this directory with `git merge --autostash {target}`"))
        .replace("except that merge;", "except that merge and `git fetch origin`;");
    let outer = " Other people work on other branches of the shared repository (the remote origin); their work reaches main when their branch is merged into it. If you learn that another branch's change affects your work and it is on main, you can bring it in with `git fetch origin` and then `git merge --autostash origin/main`.";
    match t.find(" When all ").or_else(|| t.find(" When you are done")) {
        Some(i) => format!("{}{outer}{}", &t[..i], &t[i..]),
        None => format!("{t}{outer}"),
    }
}

/// report.md from a runs.json of branches runs (None: not branches runs).
pub fn report_of(runs_json: &Path) -> Result<Option<String>, String> {
    let text = fs::read_to_string(runs_json).map_err(|e| format!("{}: {e}", runs_json.display()))?;
    let runs: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", runs_json.display()))?;
    if runs.is_empty() || !runs.iter().all(|r| r["workload"].as_str() == Some("branches")) {
        return Ok(None);
    }
    Ok(Some(format!("# Branches\n\n- source: {}\n", runs_json.display()) + &markdown(&runs)))
}

/// The shared remote and the host's clone, from a first commit of the workload's files, under `root`.
fn shared_remote(root: &Path, files: &[(String, String)]) -> Result<(PathBuf, PathBuf), String> {
    let seed_repo = root.join("seed");
    fs::create_dir_all(&seed_repo).map_err(|e| e.to_string())?;
    for (rel, content) in files {
        let p = seed_repo.join(rel);
        fs::create_dir_all(p.parent().expect("a parent")).map_err(|e| e.to_string())?;
        fs::write(p, content).map_err(|e| e.to_string())?;
    }
    git(&seed_repo, &["init", "-q", "-b", "main"]);
    git(&seed_repo, &["add", "-A"]);
    git(&seed_repo, &["commit", "-q", "-m", "init"]);
    let remote = root.join("remote.git");
    git(root, &["clone", "-q", "--bare", &seed_repo.to_string_lossy(), &remote.to_string_lossy()]);
    let host = root.join("host");
    git(root, &["clone", "-q", &remote.to_string_lossy(), &host.to_string_lossy()]);
    Ok((remote, host))
}

/// `mascc` in a person's clone, with its store.
fn person_cli(bin: &Path, home: &Path, cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin).args(args).current_dir(cwd).env("MASCC_HOME", home).env("MASCC_DAEMON", "off").stdin(Stdio::null()).output();
    match out {
        Ok(o) => (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned()),
        Err(e) => (-1, String::new(), e.to_string()),
    }
}

/// The repair turn after a branch failed to land on main: main is merged into the branch; fix every task.
fn repair_text(branch: &str, why: &str, tasks: &[Task]) -> String {
    let list: Vec<String> = tasks.iter().map(|t| format!("- task {}: {}", t.id, for_target(&crate::live::prompt(t), branch))).collect();
    format!(
        "Your branch {branch} was not merged into main: {why}\nMain (origin/main) has now been merged into {branch}, and this directory has the result. Some of your branch's work may no longer be correct against main's code. Re-read the files involved, run `python3 run_tests.py`, and fix the code so that each of the tasks below is done correctly against the current code. Do not commit. When the tests pass, stop. The tasks your branch did:\n{}",
        list.join("\n")
    )
}

struct LiveOuter {
    broken_main: u64,
    rejections: u64,
    probed: u64,
    would_pass: u64,
    conflicts: u64,
    landings: u64,
    landed: Vec<usize>,
    log: Vec<String>,
    until_correct_s: Option<f64>,
    decided: Vec<(String, String, bool)>,
}

/// One live branches run: `people` inner levels side by side (live_run on each person's clone and branch), pushes after
/// inner landings, fetches every `fetch_every` seconds, the outer landings in turn, a repair turn per failed landing.
pub fn live_branches(cfg: &BranchesConfig, template: &crate::live::LiveConfig, runner: &crate::live::AgentRunner) -> Result<Value, String> {
    use std::sync::{Arc, Mutex};
    let with_mascc = cfg.outer == "mascc";
    let bin_owned = mascc_stig_core::home::resolve(&cfg.bin.clone().unwrap_or_else(crate::sim::default_bin));
    let bin = &bin_owned;
    if with_mascc {
        check_branch_command(bin)?;
    }
    let wl = generate_long(&WorkloadParams::new(cfg.seed, 0.0), &cfg.long)?;
    let (tasks, pairs) = (wl.workload.tasks.clone(), wl.pairs.clone());
    let root = fs::canonicalize(tempfile::Builder::new().prefix(&format!("mascc-bench-branches-live-{}-", cfg.outer)).tempdir().map_err(|e| e.to_string())?.keep()).map_err(|e| e.to_string())?;
    let (remote, host) = shared_remote(&root, &wl.workload.files)?;
    let harness = root.join("oracle");
    fs::create_dir_all(&harness).map_err(|e| e.to_string())?;
    for (rel, content) in &wl.workload.harness {
        fs::write(harness.join(rel), content).map_err(|e| e.to_string())?;
    }
    let oracle = |d: &Path| Command::new("python3").arg(harness.join("oracle.py")).arg(d).env("PYTHONDONTWRITEBYTECODE", "1").output().is_ok_and(|o| o.status.success());
    let t0 = Instant::now();
    let since = || t0.elapsed().as_secs_f64();
    let people: Vec<(usize, Vec<Task>, crate::live::LiveConfig)> = (0..cfg.people)
        .map(|n| {
            let mine: Vec<Task> = tasks.iter().filter(|t| person_of(t, &pairs, cfg.people) == n).cloned().collect();
            let mut pc = template.clone();
            pc.seed = cfg.seed as i64;
            pc.condition = cfg.inner.clone();
            pc.long_workload = true;
            pc.variant = Variant::Long;
            pc.long = cfg.long.clone();
            pc.skew = 0.0;
            pc.only = Some(mine.iter().map(|t| t.id).collect());
            pc.agents = mine.len().max(1);
            pc.keep = true;
            pc.bin = Some(bin_owned.clone());
            if let Some((dir, _)) = &template.transcripts {
                pc.transcripts = Some((dir.clone(), Some(format!("branches-{}-seed{}-p{n}", cfg.outer, cfg.seed))));
            }
            pc.person = Some(PersonSetup { remote: remote.clone(), branch: branch_name(n), dirs: Arc::new(Mutex::new(None)) });
            (n, mine, pc)
        })
        .collect();
    let outer = Mutex::new(LiveOuter { broken_main: 0, rejections: 0, probed: 0, would_pass: 0, conflicts: 0, landings: 0, landed: Vec::new(), log: Vec::new(), until_correct_s: None, decided: Vec::new() });
    let git_lock: Vec<Mutex<()>> = (0..cfg.people).map(|_| Mutex::new(())).collect();
    let done: Vec<std::sync::atomic::AtomicBool> = (0..cfg.people).map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
    let counts = Mutex::new((0u64, 0u64, 0u64)); // pushes, fetches, news queued
    let results: Vec<Mutex<Option<Result<Value, String>>>> = (0..cfg.people).map(|_| Mutex::new(None)).collect();
    let publish = |main: &Path, home: &Path, branch: &str| {
        git_ok(main, &["push", "-q", "--no-verify", "origin", branch]);
        if with_mascc {
            person_cli(bin, home, main, &BRANCH_PUBLISH);
        }
        counts.lock().unwrap_or_else(|e| e.into_inner()).0 += 1;
    };
    std::thread::scope(|s| {
        // Pushes and fetches, on the wall clock.
        let (people, done, git_lock, publish, counts) = (&people, &done, &git_lock, &publish, &counts);
        s.spawn(move || {
            let mut tips: HashMap<usize, String> = HashMap::new();
            let (mut last_fetch, mut last_push) = (Instant::now(), Instant::now());
            while !done.iter().all(|d| d.load(std::sync::atomic::Ordering::Relaxed)) {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let fetch_now = last_fetch.elapsed().as_secs_f64() >= cfg.fetch_every;
                let push_now = cfg.push_every > 0.0 && last_push.elapsed().as_secs_f64() >= cfg.push_every;
                for (n, _, pc) in people {
                    if done[*n].load(std::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }
                    let Some((_, main, home)) = pc.person.as_ref().and_then(|p| p.dirs.lock().unwrap_or_else(|e| e.into_inner()).clone()) else { continue };
                    let branch = branch_name(*n);
                    let _g = git_lock[*n].lock().unwrap_or_else(|e| e.into_inner());
                    let tip = crate::sim::git_maybe_rev(&main, &branch);
                    let moved = tip.is_some() && tips.get(n) != tip.as_ref();
                    if (cfg.push_every <= 0.0 && moved) || push_now {
                        if let Some(t) = tip {
                            tips.insert(*n, t);
                        }
                        publish(&main, &home, &branch);
                    }
                    if fetch_now {
                        git_ok(&main, &["fetch", "-q", "origin"]);
                        let queued = if with_mascc {
                            let (_, out, _) = person_cli(bin, &home, &main, &BRANCH_FETCH);
                            serde_json::from_str::<Value>(&out).ok().and_then(|v| v["queued"].as_u64()).unwrap_or(0)
                        } else {
                            0
                        };
                        let mut c = counts.lock().unwrap_or_else(|e| e.into_inner());
                        c.1 += 1;
                        c.2 += queued;
                    }
                }
                if fetch_now {
                    last_fetch = Instant::now();
                }
                if push_now {
                    last_push = Instant::now();
                }
            }
        });
        for (n, mine, pc) in people {
            let (outer, git_lock, done, results, publish, oracle, since, host, harness, tasks) =
                (&outer, git_lock, done, &results, publish, &oracle, &since, &host, &harness, &tasks);
            s.spawn(move || {
                let r = (|| -> Result<Value, String> {
                    let inner = crate::live::live_run(pc, runner)?;
                    let (root, main, home) = pc.person.as_ref().and_then(|p| p.dirs.lock().unwrap_or_else(|e| e.into_inner()).clone()).ok_or("the person's run did not start")?;
                    let branch = branch_name(*n);
                    let my_ids: Vec<usize> = mine.iter().map(|t| t.id).collect();
                    let mut repairs: Vec<crate::live_agent::AgentRun> = Vec::new();
                    let mut attempts = 0u32;
                    let mut landed_at: Option<f64> = None;
                    loop {
                        attempts += 1;
                        let mut why = String::new();
                        let landed = {
                            let mut o = outer.lock().unwrap_or_else(|e| e.into_inner());
                            let _g = git_lock[*n].lock().unwrap_or_else(|e| e.into_inner());
                            publish(&main, &home, &branch);
                            let mut ids = o.landed.clone();
                            ids.extend(&my_ids);
                            let mut rejected = false;
                            if with_mascc {
                                git_ok(&main, &["fetch", "-q", "origin"]);
                                person_cli(bin, &home, &main, &BRANCH_FETCH);
                                let (code, out, err) = person_cli(bin, &home, &main, &BRANCH_CHECK);
                                if code != 0 {
                                    rejected = true;
                                    o.rejections += 1;
                                    let v: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
                                    let msgs: Vec<String> = v["findings"].as_array().into_iter().flatten().filter(|f| f["level"].as_str() != Some("warn")).map(|f| f["message"].as_str().unwrap_or("").to_string()).collect();
                                    why = if msgs.is_empty() { format!("the outer check failed: {}", err.trim()) } else { format!("the outer check (`mascc branch check`) found:\n- {}", msgs.join("\n- ")) };
                                    let (clean, green, goals) = merge_on_host(host, harness, oracle, &branch, &ids);
                                    if clean {
                                        o.probed += 1;
                                        if green && goals {
                                            o.would_pass += 1;
                                        }
                                    }
                                    git(host, &["checkout", "-q", "-B", "main", "origin/main"]);
                                    o.log.push(format!("{:.0} s: {branch} rejected by the outer check{}", since(), if clean { format!(" — probe: would {}", if green && goals { "have passed" } else { "have failed" }) } else { String::new() }));
                                }
                            }
                            let mut landed = false;
                            if !rejected {
                                let (clean, green, goals) = merge_on_host(host, harness, oracle, &branch, &ids);
                                if !clean {
                                    o.conflicts += 1;
                                    why = "it conflicts with main".into();
                                    o.log.push(format!("{:.0} s: {branch} conflicts with main", since()));
                                } else if !green {
                                    o.broken_main += 1;
                                    why = "merged into main, it broke the tests on main (post-merge CI), so it was reverted".into();
                                    o.log.push(format!("{:.0} s: {branch} merged into main BROKEN (post-merge CI), reverted", since()));
                                    git(host, &["checkout", "-q", "-B", "main", "origin/main"]);
                                } else {
                                    git(host, &["push", "-q", "--no-verify", "origin", "main"]);
                                    o.landings += 1;
                                    landed = true;
                                    o.landed.extend(&my_ids);
                                    o.log.push(format!("{:.0} s: {branch} merged into main{}", since(), if goals { "" } else { " (some goals missing)" }));
                                    let g = goals_on(harness, host);
                                    if all_goals(&g, tasks.iter().map(|t| t.id)) && oracle(host) {
                                        o.until_correct_s = Some(since());
                                    }
                                }
                            }
                            if attempts == 1 {
                                o.decided.push((branch.clone(), format!("{:.3}", since()), landed));
                            }
                            landed
                        };
                        if landed {
                            landed_at = Some(since());
                            break;
                        }
                        if attempts >= cfg.max_outer {
                            outer.lock().unwrap_or_else(|e| e.into_inner()).log.push(format!("{branch} given up after {attempts} outer attempts"));
                            break;
                        }
                        // Repair: main into the branch, then one agent turn fixes every task of the branch.
                        let _g = git_lock[*n].lock().unwrap_or_else(|e| e.into_inner());
                        git_ok(&main, &["fetch", "-q", "origin"]);
                        if !git_ok(&main, &["merge", "-q", "--no-edit", "origin/main"]) {
                            git_ok(&main, &["merge", "--abort"]);
                            outer.lock().unwrap_or_else(|e| e.into_inner()).log.push(format!("{branch}: main does not merge into the branch; given up"));
                            break;
                        }
                        let fix = format!("fix{attempts}");
                        let wt = root.join(format!("wt-{fix}"));
                        git(&main, &["worktree", "add", "-q", "-b", &fix, &wt.to_string_lossy(), &branch]);
                        drop(_g);
                        let settings = root.join("hooks.json");
                        let transcript = crate::live::transcript_file(pc, mine[0].id, 100 + attempts as i64);
                        let text = repair_text(&branch, &why, mine);
                        let mut ar = runner(&crate::live::AgentCall {
                            cfg: pc,
                            home: &home,
                            settings: settings.exists().then_some(settings.as_path()),
                            wt: &wt,
                            task: &mine[0],
                            attempt: 100 + attempts as i64,
                            kind: crate::live_agent::RunKind::Repair,
                            text: &text,
                            transcript: transcript.as_deref(),
                            env: &[],
                        });
                        ar.at_ms = Some(since() * 1000.0);
                        let _g = git_lock[*n].lock().unwrap_or_else(|e| e.into_inner());
                        git(&wt, &["add", "-A"]);
                        if !git(&wt, &["status", "--porcelain"]).is_empty() {
                            git(&wt, &["commit", "-q", "-m", &format!("{branch}: repair after the outer landing failed")]);
                        }
                        git_ok(&main, &["merge", "-q", "--no-ff", "--no-edit", &fix]);
                        git_ok(&main, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
                        repairs.push(ar);
                    }
                    done[*n].store(true, std::sync::atomic::Ordering::Relaxed);
                    let repairs_json: Vec<Value> = repairs.iter().map(|a| serde_json::to_value(a).unwrap_or(Value::Null)).collect();
                    Ok(json!({
                        "branch": branch, "tasks": my_ids, "outerAttempts": attempts, "landedAt": landed_at, "gaveUp": landed_at.is_none(),
                        "repairs": repairs_json, "inner": inner, "dir": root.to_string_lossy(),
                    }))
                })();
                done[*n].store(true, std::sync::atomic::Ordering::Relaxed);
                *results[*n].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            });
        }
    });
    let mut branches: Vec<Value> = Vec::new();
    for r in results {
        branches.push(r.into_inner().unwrap_or_else(|e| e.into_inner()).ok_or("a person's thread ended without a result")??);
    }
    let o = outer.into_inner().unwrap_or_else(|e| e.into_inner());
    let (pushes, fetches, news) = counts.into_inner().unwrap_or_else(|e| e.into_inner());
    git(&host, &["fetch", "-q", "origin"]);
    git(&host, &["checkout", "-q", "-B", "main", "origin/main"]);
    let final_goals = goals_on(&harness, &host);
    let all_correct = oracle(&host) && all_goals(&final_goals, tasks.iter().map(|t| t.id));
    // The pairs: told (a note to the feature's task about another branch, in its inner run), order and adaptation.
    let mut out_pairs: Vec<Value> = Vec::new();
    let landed_at = |b: &str| branches.iter().find(|x| x["branch"].as_str() == Some(b)).and_then(|x| x["landedAt"].as_f64());
    for p in &pairs {
        let mut m = pair_json(p, cfg.people, &tasks);
        let fb = m["featureBranch"].as_str().unwrap_or("").to_string();
        let db = m["disruptorBranch"].as_str().unwrap_or("").to_string();
        let notes: Vec<&Value> = branches
            .iter()
            .filter(|b| b["branch"].as_str() == Some(fb.as_str()))
            .flat_map(|b| b["inner"]["notes"].as_array().into_iter().flatten())
            .filter(|n| n["task"].as_u64() == Some(p.feature as u64))
            .filter(|n| n["kind"].as_str() == Some("branch") || n["message"].as_str().is_some_and(|t| t.contains(&db)))
            .collect();
        if let Some(first) = notes.first() {
            m.insert("told".into(), json!(true));
            m.insert("toldAt".into(), first["atMs"].clone());
            m.insert("toldBeforeLanding".into(), json!(true)); // inner runs end before their branch's outer landing
        }
        m.insert("featureLandedAt".into(), json!(landed_at(&fb)));
        m.insert("disruptorLandedAt".into(), json!(landed_at(&db)));
        // Decided by the second of the two branches to try to land: its first outer attempt.
        let first_try = |b: &str| o.decided.iter().find(|d| d.0 == b).map(|d| (d.1.parse::<f64>().unwrap_or(0.0), d.2));
        if let (Some((tf, okf)), Some((td, okd))) = (first_try(&fb), first_try(&db)) {
            let (second_is_feature, ok) = if tf > td { (true, okf) } else { (false, okd) };
            let other_first_landed = if second_is_feature { landed_at(&db).is_some_and(|l| l <= tf) } else { landed_at(&fb).is_some_and(|l| l <= td) };
            if other_first_landed {
                m.insert("order".into(), json!(if second_is_feature { "disruptor-first" } else { "feature-first" }));
                m.insert("adapted".into(), json!(ok));
            }
        }
        out_pairs.push(Value::Object(m));
    }
    let repairs: Vec<&Value> = branches.iter().flat_map(|b| b["repairs"].as_array().into_iter().flatten()).collect();
    let costs: Vec<Option<f64>> = repairs.iter().map(|a| a["costUsd"].as_f64()).collect();
    let inner_cost: Vec<Option<f64>> = branches.iter().map(|b| b["inner"]["costUsd"].as_f64()).collect();
    let sum_opt = |xs: &[Option<f64>]| xs.iter().try_fold(0.0, |acc, x| x.map(|v| acc + v));
    let wasted_usd = sum_opt(&costs);
    let cost_usd = sum_opt(&inner_cost).zip(wasted_usd).map(|(a, b)| a + b);
    let rec = json!({
        "workload": "branches", "mode": "live", "agent": template.agent.as_str(), "model": template.model, "condition": cfg.outer, "inner": cfg.inner.name,
        "seed": cfg.seed, "people": cfg.people,
        "long": { "features": cfg.long.features, "featureModules": cfg.long.feature_modules, "disruptors": cfg.long.disruptors, "revise": cfg.long.revise },
        "fetchEvery": cfg.fetch_every, "pushEvery": cfg.push_every, "unit": "s",
        "allCorrect": all_correct, "untilAllCorrect": if all_correct { json!(o.until_correct_s) } else { Value::Null },
        "brokenMain": o.broken_main, "outerLandings": o.landings, "outerRejections": o.rejections, "rejectionsProbed": o.probed, "rejectionsWouldPass": o.would_pass,
        "outerConflicts": o.conflicts, "pushes": pushes, "fetches": fetches, "newsQueued": news,
        "wastedRuns": repairs.len(), "wastedS": repairs.iter().map(|a| a["ms"].as_f64().unwrap_or(0.0)).sum::<f64>() / 1000.0, "wastedUsd": wasted_usd,
        "innerWastedRuns": branches.iter().map(|b| b["inner"]["metrics"]["wastedRuns"].as_f64().unwrap_or(0.0)).sum::<f64>(),
        "costUsd": cost_usd, "pairs": out_pairs, "branches": branches, "log": o.log, "wallMs": t0.elapsed().as_millis() as u64,
        "repo": if cfg.keep { json!(root.to_string_lossy()) } else { Value::Null },
    });
    if !cfg.keep {
        for b in rec["branches"].as_array().into_iter().flatten() {
            if let Some(d) = b["dir"].as_str() {
                let _ = fs::remove_dir_all(d);
            }
        }
        let _ = fs::remove_dir_all(&root);
    }
    Ok(rec)
}

/// `mascc-bench live --workload branches …`: real agents (Claude or Codex), each condition for each seed;
/// runs.json, results.csv and report.md with the table "between branches". `--dry-run` shows the plan.
pub fn live_main(get: &dyn Fn(&str) -> Option<String>, flag: &dyn Fn(&str) -> bool) -> Result<(), String> {
    use crate::live_agent::Agent;
    let num = |k: &str, d: f64| get(k).map(|s| crate::run::js_number_of(&s)).unwrap_or(d);
    let agent = Agent::parse(&get("agent").unwrap_or_else(|| "claude".into())).ok_or("unknown --agent: use claude or codex")?;
    let model = get("model").unwrap_or_else(|| if agent == Agent::Codex { "gpt-6-luna".into() } else { "haiku".into() });
    let conds: Vec<String> = get("conditions").unwrap_or_else(|| OUTER_CONDITIONS.join(",")).split(',').map(|c| c.trim().to_string()).collect();
    for c in &conds {
        if !OUTER_CONDITIONS.contains(&c.as_str()) {
            return Err(format!("unknown condition '{c}' for --workload branches (known: {})", OUTER_CONDITIONS.join(", ")));
        }
    }
    let inner_name = get("inner").unwrap_or_else(|| "warn+check".into());
    let inner = crate::live::live_condition(&inner_name).ok_or_else(|| format!("unknown --inner condition '{inner_name}'"))?;
    let long = sizes(&|k| get(k))?;
    let people = num("people", 2.0) as usize;
    let (fetch_every, push_every, max_outer) = (num("fetch-interval", 180.0), num("push-interval", 0.0), num("max-outer", 3.0) as u32);
    if !(fetch_every.is_finite() && fetch_every > 0.0 && push_every.is_finite() && push_every >= 0.0) {
        return Err("--fetch-interval must be a positive number of seconds, --push-interval 0 (after each inner landing) or more".into());
    }
    let seeds: Vec<f64> = get("seeds").or_else(|| get("seed")).unwrap_or_else(|| "1".into()).split(',').map(crate::run::js_number_of).collect();
    let bin = get("bin").map(|b| mascc_stig_core::home::resolve(Path::new(&b))).unwrap_or_else(crate::sim::default_bin);
    let branch_ok = check_branch_command(&bin);
    if flag("dry-run") {
        let mut o = format!(
            "branches: {people} people, inner condition {}, fetch every {fetch_every} s, push {}, at most {max_outer} outer attempts per branch; agent {} ({model})\n",
            inner.name,
            if push_every > 0.0 { format!("every {push_every} s") } else { "after each inner landing".into() },
            agent.as_str()
        );
        for &seed in &seeds {
            let wl = generate_long(&WorkloadParams::new(seed, 0.0), &long)?;
            o += &format!("seed {seed}:\n");
            for n in 0..people {
                let b = branch_name(n);
                o += &format!("  {b}:\n");
                for t in wl.workload.tasks.iter().filter(|t| person_of(t, &wl.pairs, people) == n) {
                    o += &format!("    t{} {}{} {}\n      {}\n", t.id, t.kind.as_str(), t.change.map(|c| format!(" {}", c.as_str())).unwrap_or_default(), t.target, for_target(&crate::live::prompt(t), &b));
                }
            }
            for p in &wl.pairs {
                let d = wl.workload.tasks.iter().find(|t| t.id == p.disruptor).expect("the disruptor");
                let f = wl.workload.tasks.iter().find(|t| t.id == p.feature).expect("the feature");
                o += &format!(
                    "  pair: t{} {}{} {} on {} → t{} on {}\n",
                    p.disruptor,
                    p.change.as_str(),
                    if p.revised { " (revised)" } else { "" },
                    p.helper,
                    branch_name(person_of(d, &wl.pairs, people)),
                    p.feature,
                    branch_name(person_of(f, &wl.pairs, people))
                );
            }
        }
        for c in &conds {
            o += &format!(
                "  {c:<6} {}\n",
                if c == "mascc" {
                    format!(
                        "`mascc {}` after each push, `mascc {}` at each fetch, the outer landing through `mascc {}`{}",
                        BRANCH_PUBLISH.join(" "),
                        BRANCH_FETCH.join(" "),
                        BRANCH_CHECK.join(" "),
                        match &branch_ok {
                            Ok(()) => String::new(),
                            Err(e) => format!(" — WILL FAIL: {e}"),
                        }
                    )
                } else {
                    "git push / git fetch only; the outer landing is a merge into main, then post-merge CI (the oracle)".into()
                }
            );
        }
        print!("{o}");
        return Ok(());
    }
    if conds.iter().any(|c| c == "mascc") {
        branch_ok?;
    }
    let max_load: f64 = get("max-load").map(|s| crate::run::js_number_of(&s)).unwrap_or(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) as f64 / 2.0);
    let out = get("out").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("bench/results/live-branches-{}", mascc_stig_core::clock::iso(mascc_stig_core::clock::wall_ms()).replace([':', '.'], "-"))));
    fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let keep_transcripts = if flag("no-keep-transcripts") { false } else { flag("keep-transcripts") || agent == Agent::Codex };
    let mut template = crate::live::LiveConfig::new(inner.clone());
    template.agent = agent;
    template.model = model.clone();
    template.budget_usd = num("budget-usd", 0.5);
    template.timeout_ms = (num("timeout-min", 10.0) * 60_000.0) as u64;
    template.max_recoveries = num("max-recoveries", 2.0) as i64;
    template.keep_transcripts = keep_transcripts;
    template.transcripts = keep_transcripts.then(|| (out.join("transcripts"), None));
    if keep_transcripts {
        fs::create_dir_all(out.join("transcripts")).map_err(|e| e.to_string())?;
    }
    let t0 = Instant::now();
    let mut runs: Vec<Value> = Vec::new();
    for &seed in &seeds {
        for c in &conds {
            if !flag("allow-busy") {
                crate::live::wait_for_quiet(max_load, num("wait-busy-min", 30.0) * 60_000.0)?;
            }
            let cfg = BranchesConfig { seed, people, outer: c.clone(), inner: inner.clone(), long: long.clone(), fetch_every, push_every, max_outer, bin: Some(bin.clone()), keep: flag("keep") };
            let r = live_branches(&cfg, &template, &crate::live::default_runner)?;
            eprintln!(
                "  {:<6} seed={}: all correct {}, broken main {}, outer rejections {} ({} would pass), wasted {} runs, until correct {} s",
                c,
                mascc_stig_core::json::js_number(seed),
                r["allCorrect"],
                r["brokenMain"],
                r["outerRejections"],
                r["rejectionsWouldPass"],
                r["wastedRuns"],
                r["untilAllCorrect"]
            );
            runs.push(r);
            // Written after each run, so a stopped sweep keeps what it measured.
            fs::write(out.join("runs.json"), mascc_stig_core::json::pretty(&Value::from(runs.clone()))).map_err(|e| e.to_string())?;
        }
    }
    fs::write(out.join("results.csv"), to_csv(&runs)).map_err(|e| e.to_string())?;
    let meta = format!(
        "# Branches (live)\n\n- agent: {} ({model})\n- people: {people}\n- inner condition: {}\n- workload: {} features × {}, {} disruptors{}\n- fetch every {fetch_every} s; push {}\n- seeds: {}\n- total time: {} s\n",
        agent.as_str(),
        inner.name,
        long.features,
        long.feature_modules,
        long.disruptors,
        long.revise.map(|r| format!(", revise {r}")).unwrap_or_default(),
        if push_every > 0.0 { format!("every {push_every} s") } else { "after each inner landing".into() },
        seeds.iter().map(|s| mascc_stig_core::json::js_number(*s)).collect::<Vec<_>>().join(","),
        crate::run::to_fixed(t0.elapsed().as_secs_f64(), 0)
    );
    fs::write(out.join("report.md"), meta + &markdown(&runs)).map_err(|e| e.to_string())?;
    print!("{}", markdown(&runs));
    println!("\nwrote {}/{{runs.json,results.csv,report.md}}", out.display());
    Ok(())
}

// ---- The table "between branches" (runs.json values of sim and live runs) ----

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = xs.len();
    Some(if n % 2 == 1 { xs[n / 2] } else { (xs[n / 2 - 1] + xs[n / 2]) / 2.0 })
}

fn n(r: &Value, k: &str) -> f64 {
    r[k].as_f64().unwrap_or(0.0)
}

/// The rows of the table, one per (agent, condition), in the order the runs came.
pub fn rows(runs: &[Value]) -> Vec<(String, BTreeMap<&'static str, String>)> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&Value>> = HashMap::new();
    for r in runs.iter().filter(|r| r["workload"].as_str() == Some("branches")) {
        let key = format!("{}{}", r["agent"].as_str().map(|a| format!("{a} ")).unwrap_or_default(), r["condition"].as_str().unwrap_or(""));
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(r);
    }
    order
        .into_iter()
        .map(|key| {
            let rs = &groups[&key];
            let pairs: Vec<&Value> = rs.iter().flat_map(|r| r["pairs"].as_array().into_iter().flatten()).collect();
            let decided: Vec<&&Value> = pairs.iter().filter(|p| !p["order"].is_null()).collect();
            let sum = |k: &str| rs.iter().map(|r| n(r, k)).sum::<f64>();
            let unit = rs[0]["unit"].as_str().unwrap_or("rounds");
            let until = median(rs.iter().filter_map(|r| r["untilAllCorrect"].as_f64()).collect());
            let mut m = BTreeMap::new();
            m.insert("runs", rs.len().to_string());
            m.insert("all correct", format!("{}/{}", rs.iter().filter(|r| r["allCorrect"].as_bool() == Some(true)).count(), rs.len()));
            m.insert("pairs", pairs.len().to_string());
            m.insert("told before landing", pairs.iter().filter(|p| p["toldBeforeLanding"].as_bool() == Some(true)).count().to_string());
            m.insert(
                "adapted before",
                format!("{}/{}", decided.iter().filter(|p| p["adapted"].as_bool() == Some(true)).count(), decided.len()),
            );
            m.insert("broken main", mascc_stig_core::json::js_number(sum("brokenMain")));
            m.insert("outer rejections (would pass)", format!("{} ({}/{})", sum("outerRejections"), sum("rejectionsWouldPass"), sum("rejectionsProbed")));
            m.insert("outer conflicts", mascc_stig_core::json::js_number(sum("outerConflicts")));
            let wasted = if rs.iter().any(|r| r.get("wastedRuns").is_some()) {
                format!(
                    "{} runs, {} s{}",
                    sum("wastedRuns"),
                    crate::run::to_fixed(sum("wastedS"), 0),
                    if rs.iter().all(|r| r["wastedUsd"].is_number()) { format!(", ${}", crate::run::to_fixed(sum("wastedUsd"), 2)) } else { String::new() }
                )
            } else {
                format!("{} of {} tool calls", sum("fixSteps"), sum("steps"))
            };
            m.insert("wasted (outer repairs)", wasted);
            m.insert(
                "until both correct (median)",
                until.map(|u| format!("{} {}", if unit == "s" { crate::run::to_fixed(u, 0) } else { mascc_stig_core::json::js_number(u) }, unit)).unwrap_or_else(|| "—".into()),
            );
            (key, m)
        })
        .collect()
}

pub const COLUMNS: [&str; 10] = [
    "runs",
    "all correct",
    "pairs",
    "told before landing",
    "adapted before",
    "broken main",
    "outer rejections (would pass)",
    "outer conflicts",
    "wasted (outer repairs)",
    "until both correct (median)",
];

/// report.md's section "Between branches" (empty without branches runs).
pub fn markdown(runs: &[Value]) -> String {
    let rows = rows(runs);
    if rows.is_empty() {
        return String::new();
    }
    let cols = &COLUMNS;
    let mut o = String::from("\n## Between branches\n\n");
    o += "Coordination between people's branches: `git` is git only (today's practice), `mascc` is mascc's branch coordination (publish, fetch, the outer check). Pairs cross branches: a disruptor on one branch changes a helper a feature on another branch uses. *Told before landing*: the feature's agent was told about the change before its branch landed into main. *Adapted before*: of the pairs whose second branch's landing decided them, the second branch's first outer landing landed correctly (it had adapted). *Broken main*: outer merges that broke main (post-merge CI, reverted). *Outer rejections*: by the outer check, probed (would the merge have passed?). *Wasted*: the outer repairs' agent work.\n\n";
    o += &format!("| condition | {} |\n|---|{}\n", cols.join(" | "), "---|".repeat(cols.len()));
    for (key, m) in &rows {
        o += &format!("| {key} | {} |\n", cols.iter().map(|c| m.get(c).cloned().unwrap_or_default()).collect::<Vec<_>>().join(" | "));
    }
    o
}

/// results.csv of branches runs: one line per run.
pub fn to_csv(runs: &[Value]) -> String {
    let keys = [
        "condition", "inner", "seed", "people", "allCorrect", "untilAllCorrect", "unit", "brokenMain", "outerLandings", "outerRejections", "rejectionsProbed",
        "rejectionsWouldPass", "outerConflicts", "fixSteps", "steps", "fixAgents", "wastedRuns", "wastedS", "wastedUsd", "costUsd",
    ];
    let mut o = format!("agent,{},pairs,toldBeforeLanding,adapted\n", keys.join(","));
    for r in runs.iter().filter(|r| r["workload"].as_str() == Some("branches")) {
        let pairs = r["pairs"].as_array().cloned().unwrap_or_default();
        let cell = |v: &Value| match v {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        o += &format!(
            "{},{},{},{},{}\n",
            cell(&r["agent"]),
            keys.iter().map(|k| cell(&r[*k])).collect::<Vec<_>>().join(","),
            pairs.len(),
            pairs.iter().filter(|p| p["toldBeforeLanding"].as_bool() == Some(true)).count(),
            pairs.iter().filter(|p| p["adapted"].as_bool() == Some(true)).count(),
        );
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_pair_crosses_branches() {
        for seed in 1..=6 {
            let wl = generate_long(&WorkloadParams::new(seed as f64, 0.0), &DEFAULT_BRANCHES).unwrap();
            for people in 2..=3 {
                for p in &wl.pairs {
                    let d = wl.workload.tasks.iter().find(|t| t.id == p.disruptor).unwrap();
                    let f = wl.workload.tasks.iter().find(|t| t.id == p.feature).unwrap();
                    assert_ne!(person_of(d, &wl.pairs, people), person_of(f, &wl.pairs, people), "seed {seed}, {people} people");
                }
            }
        }
    }

    #[test]
    fn the_table_counts_pairs_and_rejections() {
        let run = |c: &str, broken: u64, rej: u64, pass: u64, told: bool| {
            json!({"workload": "branches", "condition": c, "unit": "rounds", "allCorrect": true, "untilAllCorrect": 100, "brokenMain": broken,
                   "outerRejections": rej, "rejectionsProbed": rej, "rejectionsWouldPass": pass, "outerConflicts": 0, "fixSteps": 10, "steps": 100,
                   "pairs": [{"toldBeforeLanding": told, "order": "disruptor-first", "adapted": told}, {"toldBeforeLanding": false, "order": null, "adapted": null}]})
        };
        let md = markdown(&[run("git", 1, 0, 0, false), run("mascc", 0, 1, 0, true)]);
        assert!(md.contains("| git | 1 | 1/1 | 2 | 0 | 0/1 | 1 | 0 (0/0) | 0 | 10 of 100 tool calls | 100 rounds |"), "{md}");
        assert!(md.contains("| mascc | 1 | 1/1 | 2 | 1 | 1/1 | 0 | 1 (0/1) | 0 | 10 of 100 tool calls | 100 rounds |"), "{md}");
        assert!(to_csv(&[run("git", 1, 0, 0, false)]).lines().count() == 2);
        assert_eq!(markdown(&[json!({"condition": "warn"})]), "");
    }

    #[test]
    fn a_mascc_without_branch_commands_fails_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("mascc");
        fs::write(&fake, "#!/bin/sh\necho \"mascc: unknown command '$1'\" >&2\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let e = check_branch_command(&fake).unwrap_err();
        assert!(e.contains("needs `mascc branch publish|fetch|check`") && e.contains("unknown command 'branch'") && e.contains("--conditions git"), "{e}");
    }
}
