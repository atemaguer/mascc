//! Replay a golden trace ([`crate::trace`]) against a mascc build and report where its answers differ from the recorded
//! ones.
//!
//! The build is MASCC_BIN, as for the conformance tests. For each trace: rebuild the repository from its bundle in a new
//! directory, then for each event in order put every branch and worktree back to the state recorded before it (the
//! agents' edits, commits and merges between hook calls), write the local policy the run had, run the event (a hook with
//! its stdin, or a command) with its env and cwd, and compare: the exit code, the output (hook JSON: the decision and
//! the warning text; commands: their output, JSON by structure), and what the event changed in git. Times, durations
//! and the run's directory are normalized; commit ids are compared as they are (commit dates are fixed).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::names::{env, mascc_env_vars};
use crate::trace::{
    expand_states, git_run, git_run_input, git_state, list_worktrees, normalize_output, recorded_env, replace_paths,
    worktree_state, GitState, Trace, TraceEvent, WorktreeState, HOME, ROOT,
};
use crate::{argv, mascc_bin, process, stable, to_json};

/// One difference between the recording and the replay.
#[derive(Debug, Clone)]
pub struct Difference {
    pub seq: usize,
    /// "hook PreToolUse Read (session)", "command land --json"
    pub event: String,
    /// code | output | decision | context | state | restore
    pub field: &'static str,
    pub recorded: Value,
    pub replayed: Value,
}

impl Difference {
    pub fn to_json(&self) -> Value {
        json!({"seq": self.seq, "event": self.event, "field": self.field, "recorded": self.recorded, "replayed": self.replayed})
    }
}

#[derive(Debug, Clone)]
pub struct ReplayResult {
    pub trace: String,
    pub events: usize,
    pub hooks: usize,
    pub commands: usize,
    pub differences: Vec<Difference>,
    /// The replay's directory (kept with `keep`).
    pub root: PathBuf,
}

impl ReplayResult {
    pub fn to_json(&self) -> Value {
        json!({"trace": self.trace, "events": self.events, "hooks": self.hooks, "commands": self.commands,
               "differences": self.differences.iter().map(Difference::to_json).collect::<Vec<_>>(), "root": self.root.to_string_lossy()})
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReplayOptions {
    /// The mascc command line (default: MASCC_BIN, else this workspace's build).
    pub bin: Option<Vec<String>>,
    pub keep: bool,
    /// Stop after this many differences (default 50).
    pub max_differences: Option<usize>,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let r = git_run(cwd, args, &[]);
    if r.code != 0 {
        return Err(format!("git {} (in {}): {}", args.join(" "), cwd.display(), r.err));
    }
    Ok(r.out)
}

/// A trace file, with every event's states filled in.
pub fn load_trace(file: &Path) -> Trace {
    let text = fs::read_to_string(file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    let mut t: Trace = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    t.events = expand_states(t.events);
    t
}

/// The hook's time limits during a replay, unless the trace recorded them: none a loaded machine can reach. The
/// recording ran within mascc's own limits (else its answers would say the machine was busy); with them, a replay on a
/// busy machine gives up a sync the recording made (a hook that took 7 s before its merge has no time left for it in
/// a 10 s timeout), and differs. The limits themselves are tested in sync.rs and merge.rs.
const TIME_LIMITS: &[(&str, &str)] = &[(env::SYNC_BUDGET_MS, "60000"), (env::HOOK_SPENT_MS, "60000"), (env::TEST_HOOK_TIMEOUT_MS, "120000")];

/// Rebuild the repository: the main worktree at <root>/<trace.main>, every recorded object and branch from the bundle.
fn rebuild(trace: &Trace, bundle: &Path, root: &Path) -> Result<PathBuf, String> {
    let main = root.join(&trace.main);
    fs::create_dir_all(&main).map_err(|e| e.to_string())?;
    git(&main, &["init", "-q"])?;
    git(&main, &["fetch", "-q", "--update-head-ok", &bundle.to_string_lossy(), "refs/*:refs/*"])?;
    Ok(main)
}

/// Put a worktree's HEAD, index and files to `want` (its branch must exist).
fn restore_worktree(abs: &Path, want: &WorktreeState) -> Result<(), String> {
    if let Some(b) = &want.branch {
        git(abs, &["symbolic-ref", "HEAD", b])?;
    } else if let Some(h) = &want.head {
        git(abs, &["update-ref", "--no-deref", "HEAD", h])?;
    }
    if let Some(tree) = &want.tree {
        // Index := the current files (so files not in `want` are removed), then files and index := want.tree.
        let now = worktree_state(abs, abs, false);
        if let Some(t) = &now.tree {
            git(abs, &["read-tree", t])?;
        }
        git(abs, &["read-tree", "-u", "--reset", tree])?;
    }
    if let Some(i) = &want.index {
        git(abs, &["read-tree", i])?;
    }
    git_run(abs, &["update-index", "-q", "--refresh"], &[]);
    Ok(())
}

fn same_worktree(a: Option<&WorktreeState>, b: Option<&WorktreeState>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.head == b.head && a.branch == b.branch && a.index == b.index && a.tree == b.tree,
        _ => false,
    }
}

fn real(p: &Path) -> Option<PathBuf> {
    p.canonicalize().ok()
}

/// Put the repository to a recorded state: worktrees added or removed, branches set, each worktree's HEAD and files.
/// `current`: the repository's state now (what the previous event left), so that only what differs is touched.
fn restore(main: &Path, root: &Path, want: &GitState, current: &GitState) -> Result<(), String> {
    let want_paths: Vec<(PathBuf, &WorktreeState)> = want.worktrees.iter().map(|w| (root.join(&w.path), w)).collect();
    let main_real = real(main);
    let mut removed = false;
    for abs in list_worktrees(main) {
        let abs_real = real(&abs);
        if abs_real == main_real || want_paths.iter().any(|(p, _)| p.exists() && real(p) == abs_real) {
            continue;
        }
        git_run(main, &argv!["worktree", "remove", "--force", &abs], &[]);
        removed = true;
    }
    if removed {
        git_run(main, &["worktree", "prune"], &[]);
    }
    // Branches first: a worktree's HEAD names one.
    let mut lines: Vec<String> = Vec::new();
    for (r, oid) in &want.refs {
        if current.refs.get(r) != Some(oid) {
            lines.push(format!("update {r} {oid}"));
        }
    }
    for r in current.refs.keys() {
        if !want.refs.contains_key(r) {
            lines.push(format!("delete {r}"));
        }
    }
    if !lines.is_empty() {
        let r = git_run_input(main, &["update-ref", "--stdin"], &[], Some(&format!("{}\n", lines.join("\n"))));
        if r.code != 0 {
            return Err(format!("git update-ref: {}", r.err));
        }
    }
    let now: BTreeMap<&str, &WorktreeState> = current.worktrees.iter().map(|w| (w.path.as_str(), w)).collect();
    for (abs, w) in &want_paths {
        if !abs.exists() {
            fs::create_dir_all(abs.parent().expect("a parent")).map_err(|e| e.to_string())?;
            git(main, &["worktree", "add", "-q", "--force", "--detach", &abs.to_string_lossy(), w.head.as_deref().unwrap_or("HEAD")])?;
        }
        if !same_worktree(now.get(w.path.as_str()).copied(), Some(w)) {
            restore_worktree(abs, w)?;
        }
    }
    Ok(())
}

/// The replay's state directory for the repository (found by its repo.json), or None before `setup` made it.
fn state_dir(home: &Path, main: &Path) -> Option<PathBuf> {
    let repos = home.join("repos");
    let common = real(&main.join(".git"))?;
    for d in fs::read_dir(&repos).ok()?.flatten() {
        let Ok(text) = fs::read_to_string(d.path().join("repo.json")) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        if let Some(c) = v["commonDir"].as_str() {
            if real(Path::new(c)).as_ref() == Some(&common) {
                return Some(d.path());
            }
        }
    }
    None
}

fn describe(e: &TraceEvent) -> String {
    if e.kind == "command" {
        return format!("command {}", e.args.join(" "));
    }
    match serde_json::from_str::<Value>(e.stdin.as_deref().unwrap_or("{}")) {
        Ok(p) => {
            let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
            let tool = s("tool_name").map(|t| format!(" {t}")).unwrap_or_default();
            format!("hook {}{tool} ({})", s("hook_event_name").unwrap_or("?".into()), s("session_id").unwrap_or("?".into()))
        }
        Err(_) => "hook (unparseable stdin)".into(),
    }
}

struct HookOut {
    decision: Option<String>,
    context: Vec<String>,
    rest: Value,
}

fn hook_out(stdout: &str) -> HookOut {
    if stdout.trim().is_empty() {
        return HookOut { decision: None, context: Vec::new(), rest: Value::Null };
    }
    match serde_json::from_str::<Value>(stdout) {
        Ok(Value::Object(mut o)) => {
            let mut h = match o.get("hookSpecificOutput") {
                Some(Value::Object(h)) => h.clone(),
                _ => Map::new(),
            };
            let decision = h.get("permissionDecision").and_then(Value::as_str).map(str::to_string);
            let context = h.get("additionalContext").and_then(Value::as_str).map(|c| c.split('\n').map(str::to_string).collect()).unwrap_or_default();
            h.remove("permissionDecision");
            h.remove("additionalContext");
            o.insert("hookSpecificOutput".into(), Value::Object(h));
            HookOut { decision, context, rest: normalize_output(&to_json(&Value::Object(o))) }
        }
        // JSON that isn't an object: as JavaScript spreads it ({...o} of a non-object has no keys).
        Ok(_) => HookOut { decision: None, context: Vec::new(), rest: normalize_output(&to_json(&json!({"hookSpecificOutput": {}}))) },
        Err(_) => HookOut { decision: None, context: vec![stdout.to_string()], rest: Value::Null },
    }
}

/// The first place two JSON values differ: its path, and the two values there.
pub fn first_difference(a: &Value, b: &Value, at: &str) -> (String, Value, Value) {
    if stable(a) == stable(b) {
        return (at.to_string(), a.clone(), b.clone());
    }
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return (format!("{at}.length"), json!(x.len()), json!(y.len()));
            }
            if let Some(i) = (0..x.len()).find(|&i| stable(&x[i]) != stable(&y[i])) {
                return first_difference(&x[i], &y[i], &format!("{at}[{i}]"));
            }
        }
        (Value::Object(x), Value::Object(y)) => {
            let mut keys: Vec<&String> = x.keys().collect();
            keys.extend(y.keys().filter(|k| !x.contains_key(*k)));
            for k in keys {
                let (xa, yb) = (x.get(k), y.get(k));
                if xa.map(stable) != yb.map(stable) {
                    return match (xa, yb) {
                        (Some(xa), Some(yb)) => first_difference(xa, yb, &format!("{at}.{k}")),
                        _ => (format!("{at}.{k}"), xa.cloned().unwrap_or(Value::Null), yb.cloned().unwrap_or(Value::Null)),
                    };
                }
            }
        }
        _ => {}
    }
    (at.to_string(), a.clone(), b.clone())
}

/// A state without its pins (a replay doesn't make them).
fn state_key(s: &GitState) -> String {
    let worktrees: Vec<WorktreeState> = s.worktrees.iter().map(|w| WorktreeState { pin: None, ..w.clone() }).collect();
    stable(&json!({"refs": s.refs, "worktrees": worktrees}))
}

/// What an event changed in git: branches and worktrees whose state differs between before and after.
fn changes(before: &GitState, after: &GitState) -> Value {
    let mut out = Map::new();
    let refs: BTreeSet<&String> = before.refs.keys().chain(after.refs.keys()).collect();
    for r in refs {
        if before.refs.get(r) != after.refs.get(r) {
            out.insert(r.clone(), after.refs.get(r).map(|s| json!(s)).unwrap_or(Value::Null));
        }
    }
    let b: BTreeMap<&str, &WorktreeState> = before.worktrees.iter().map(|w| (w.path.as_str(), w)).collect();
    for w in &after.worktrees {
        if !same_worktree(b.get(w.path.as_str()).copied(), Some(w)) {
            out.insert(format!("worktree {}", w.path), json!({"head": w.head, "branch": w.branch, "index": w.index, "tree": w.tree}));
        }
    }
    for w in &before.worktrees {
        if !after.worktrees.iter().any(|a| a.path == w.path) {
            out.insert(format!("worktree {}", w.path), Value::Null);
        }
    }
    Value::Object(out)
}

/// Replay one trace.
pub fn replay(file: &Path, opts: &ReplayOptions) -> ReplayResult {
    let trace = load_trace(file);
    let abs_file = if file.is_absolute() { file.to_path_buf() } else { std::env::current_dir().expect("cwd").join(file) };
    let bundle = abs_file.parent().expect("a directory").join(&trace.bundle);
    let root = tempfile::Builder::new().prefix("mascc-replay-").tempdir().expect("a temp dir").keep().canonicalize().expect("the replay root");
    let home = root.join(".replay-home");
    fs::create_dir(&home).expect("home");
    let bin = opts.bin.clone().unwrap_or_else(mascc_bin);
    let max = opts.max_differences.unwrap_or(50);
    let mut result =
        ReplayResult { trace: trace.name.clone(), events: trace.events.len(), hooks: 0, commands: 0, differences: Vec::new(), root: root.clone() };
    run_events(&trace, &bundle, &root, &home, &bin, max, &mut result);
    if !opts.keep {
        let _ = fs::remove_dir_all(&root);
    }
    result
}

fn run_events(trace: &Trace, bundle: &Path, root: &Path, home: &Path, bin: &[String], max: usize, result: &mut ReplayResult) {
    let main = match rebuild(trace, bundle, root) {
        Ok(m) => m,
        Err(e) => {
            result.differences.push(Difference { seq: 0, event: "rebuild".into(), field: "restore", recorded: json!("the bundle"), replayed: json!(e) });
            return;
        }
    };
    let mut current = git_state(&main, root, false);
    let (root_s, home_s) = (root.to_string_lossy().into_owned(), home.to_string_lossy().into_owned());
    let sub = |s: &str| s.replace(ROOT, &root_s).replace(HOME, &home_s);
    let unsub = |s: &str| replace_paths(&replace_paths(s, home, HOME), root, ROOT);
    let skip: Vec<&str> = recorded_env().into_iter().chain(mascc_env_vars()).chain(["MASCC_BIN"]).collect();
    let mut base_env: BTreeMap<String, String> = process::current_env().into_iter().filter(|(k, _)| !skip.contains(&k.as_str())).collect();
    // The hook finds mascc on its PATH, as in the sandbox (what a warning names depends on it: spec/hooks.md).
    base_env.insert("PATH".into(), crate::sandbox_path().into());
    for e in &trace.events {
        if result.differences.len() >= max {
            break;
        }
        let label = describe(e);
        let mut diffs: Vec<(&'static str, Value, Value)> = Vec::new();
        if state_key(&current) != state_key(e.before()) {
            if let Err(err) = restore(&main, root, e.before(), &current) {
                result.differences.push(Difference { seq: e.seq, event: label, field: "restore", recorded: json!("the recorded state"), replayed: json!(err) });
                current = git_state(&main, root, false);
                continue;
            }
        }
        let mascc_home = e.env_var(env::HOME).map(|h| PathBuf::from(sub(h))).unwrap_or_else(|| home.join(".mascc"));
        if let Some(sd) = state_dir(&mascc_home, &main) {
            let f = sd.join("policy.json");
            match &e.local_policy {
                None => {
                    let _ = fs::remove_file(&f);
                }
                Some(p) => fs::write(&f, sub(p)).expect("write the local policy"),
            }
        }
        let mut env_map = base_env.clone();
        env_map.insert("HOME".into(), home_s.clone());
        for (k, v) in &e.env {
            if let Some(v) = v.as_str() {
                env_map.insert(k.clone(), sub(v));
            }
        }
        env_map.insert(env::HOME.into(), mascc_home.to_string_lossy().into_owned());
        for (k, v) in TIME_LIMITS {
            env_map.entry(k.to_string()).or_insert_with(|| v.to_string());
        }
        let cwd = PathBuf::from(sub(&e.cwd));
        let args: Vec<String> = e.args.iter().map(|a| sub(a)).collect();
        let input = sub(e.stdin.as_deref().unwrap_or(""));
        let r = process::spawn(&argv![bin, &args], if cwd.exists() { &cwd } else { &main }, Some(&input), Some(&env_map));
        let stdout = unsub(&r.stdout);
        if e.kind == "hook" {
            result.hooks += 1;
        } else {
            result.commands += 1;
        }
        if r.code != e.code {
            diffs.push(("code", json!(e.code), json!(r.code)));
        }
        if e.kind == "hook" {
            let (want, got) = (hook_out(&e.stdout), hook_out(&stdout));
            if want.decision != got.decision {
                diffs.push(("decision", json!(want.decision), json!(got.decision)));
            }
            let wc: Vec<String> = want.context.iter().map(|l| stable(&normalize_output(l))).collect();
            let gc: Vec<String> = got.context.iter().map(|l| stable(&normalize_output(l))).collect();
            if wc != gc {
                let at = (0..wc.len()).find(|&k| gc.get(k) != Some(&wc[k])).unwrap_or(wc.len());
                let three = |c: &[String]| {
                    let s = c.iter().skip(at).take(3).cloned().collect::<Vec<_>>().join("\n");
                    if s.is_empty() {
                        "(nothing)".to_string()
                    } else {
                        s
                    }
                };
                diffs.push(("context", json!(three(&want.context)), json!(three(&got.context))));
            }
            if stable(&want.rest) != stable(&got.rest) {
                diffs.push(("output", want.rest, got.rest));
            }
        } else {
            let (wj, gj) = (normalize_output(&e.stdout), normalize_output(&stdout));
            if stable(&wj) != stable(&gj) {
                if !wj.is_string() && !gj.is_string() {
                    let (p, a, b) = first_difference(&wj, &gj, "$");
                    diffs.push(("output", json!(format!("{p}: {}", to_json(&a))), json!(format!("{p}: {}", to_json(&b)))));
                } else {
                    let w: Vec<&str> = e.stdout.split('\n').collect();
                    let g: Vec<&str> = stdout.split('\n').collect();
                    let i = (0..w.len()).find(|&k| stable(&normalize_output(w[k])) != stable(&normalize_output(g.get(k).copied().unwrap_or(""))));
                    // JavaScript's findIndex gives -1 when the lines agree (the outputs differ in their length).
                    let (from, to) = match i {
                        Some(i) => (i, i + 3),
                        None => (0, 2),
                    };
                    let slice = |v: &[&str]| v.iter().skip(from).take(to.saturating_sub(from)).copied().collect::<Vec<_>>().join("\n");
                    diffs.push(("output", json!(slice(&w)), json!(slice(&g))));
                }
            }
        }
        // What the event changed in git, recorded vs replayed.
        let after = git_state(&main, root, false);
        let want = changes(e.before(), e.after());
        let got = changes(e.before(), &after);
        current = after;
        if stable(&want) != stable(&got) {
            diffs.push(("state", want, got));
        }
        for (field, recorded, replayed) in diffs {
            result.differences.push(Difference { seq: e.seq, event: label.clone(), field, recorded, replayed });
        }
    }
}

/// The replay's result as text: one line, then each difference with both values.
pub fn format_result(r: &ReplayResult) -> String {
    let n = r.differences.len();
    let mut lines = vec![format!(
        "{}: {} events ({} hook calls, {} commands), {n} difference{}",
        r.trace,
        r.events,
        r.hooks,
        r.commands,
        if n == 1 { "" } else { "s" }
    )];
    let show = |v: &Value| match v {
        Value::String(s) => s.replace('\n', "\n              "),
        other => to_json(other),
    };
    for d in &r.differences {
        lines.push(format!("  #{} {}: {}", d.seq, d.event, d.field));
        lines.push(format!("    recorded: {}", show(&d.recorded)));
        lines.push(format!("    replayed: {}", show(&d.replayed)));
    }
    format!("{}\n", lines.join("\n"))
}
