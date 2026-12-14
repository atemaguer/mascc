//! Process startup and result parsing for the live bench: one `claude -p` or `codex exec`
//! process per task attempt, with a bounded lifetime and the same result shape for either CLI. Scheduling and
//! integration are in live.rs.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::live_report::{js_num, js_slice, js_slice_end};
use crate::transcripts::{auth_secrets, rollout_files, save_transcript};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    #[default]
    Claude,
    Codex,
}

impl Agent {
    pub fn as_str(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }
    pub fn parse(s: &str) -> Option<Agent> {
        match s {
            "claude" => Some(Agent::Claude),
            "codex" => Some(Agent::Codex),
            _ => None,
        }
    }
}

/// Claude's shell allowlist. Codex has a workspace sandbox but no equivalent tool allowlist.
///
/// Version 1 (the first 16 entries) was in force until 2026-11-24: most Claude runs then had a permission denial, a
/// compound command with `echo` or another unlisted harmless program (`cmd; echo "exit=$?"`), usually retried in
/// another form, and once a denied write left a task unfinished. Version 2 adds shell built-ins and read-only tools a
/// coding agent uses. None of them reaches the network, and none runs another program; writes stay with Edit and
/// Write and with redirections, which Claude's own check keeps to the working directory under `acceptEdits`.
/// Bump ALLOWLIST_VERSION whenever this list changes: runs.json and report.md carry it, and the report never puts two
/// versions in one table.
pub const TOOLS: [&str; 44] = [
    "Read",
    "Edit",
    "Write",
    "Grep",
    "Glob",
    "Bash(python3:*)",
    "Bash(ls:*)",
    "Bash(cat:*)",
    "Bash(grep:*)",
    "Bash(rg:*)",
    "Bash(head:*)",
    "Bash(tail:*)",
    "Bash(sed -n:*)",
    "Bash(git status:*)",
    "Bash(git diff:*)",
    "Bash(git log:*)",
    // Version 2: shell built-ins.
    "Bash(echo:*)",
    "Bash(printf:*)",
    "Bash(pwd:*)",
    "Bash(true:*)",
    "Bash(false:*)",
    "Bash(test:*)",
    "Bash(set -e:*)",
    "Bash(set -u:*)",
    "Bash(set -o pipefail:*)",
    // Version 2: read-only tools.
    "Bash(wc:*)",
    "Bash(sort:*)",
    "Bash(uniq:*)",
    "Bash(cut:*)",
    "Bash(tr:*)",
    "Bash(nl:*)",
    "Bash(od:*)",
    "Bash(diff:*)",
    "Bash(cmp:*)",
    "Bash(file:*)",
    "Bash(stat:*)",
    "Bash(basename:*)",
    "Bash(dirname:*)",
    // Version 2: read-only git.
    "Bash(git show:*)",
    "Bash(git grep:*)",
    "Bash(git ls-files:*)",
    "Bash(git ls-tree:*)",
    "Bash(git rev-parse:*)",
    "Bash(git merge-base:*)",
];
/// The version of TOOLS (see there). Results without `allowlistVersion` were run with version 1.
pub const ALLOWLIST_VERSION: u32 = 2;
/// Added for --workload long, whose prompts allow bringing main in (`git merge --autostash main`).
pub const LONG_TOOLS: [&str; 1] = ["Bash(git merge:*)"];
/// Added for the warn+uncommitted condition: the command its warnings name (`mascc` is on the agent's PATH).
pub const PEEK_TOOLS: [&str; 1] = ["Bash(mascc diff --uncommitted:*)"];

#[derive(Debug, Clone, Default)]
pub struct AgentConfig {
    pub agent: Agent,
    pub model: String,
    pub budget_usd: f64,
    pub timeout_ms: u64,
    /// Claude: tools allowed beyond the default list (LONG_TOOLS for --workload long).
    pub extra_tools: Vec<String>,
    /// Keep what the model saw (--keep-transcripts): Codex runs without --ephemeral, Claude prints stream-json.
    pub keep_transcripts: bool,
    /// A directory put first on the agent's PATH (warn+uncommitted: it holds a `mascc` that runs the build).
    pub path_prefix: Option<PathBuf>,
    /// Claude Code's Bash timeouts for a slow suite (live::bash_timeout_env).
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    #[default]
    Initial,
    Repair,
    Redo,
}

/// One agent run, as runs.json keeps it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Agent>,
    pub task: i64,
    pub attempt: i64,
    pub kind: RunKind,
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub ms: f64,
    pub cost_usd: Option<f64>,
    /// Codex includes cached input in this total; Claude reports uncached input here. See usage for native fields.
    pub input_tokens: f64,
    pub cache_read_tokens: f64,
    pub cache_creation_tokens: f64,
    pub output_tokens: f64,
    /// Native usage fields, preserved without estimating missing values.
    #[serde(default)]
    pub usage: Option<Map<String, Value>>,
    pub turns: Option<f64>,
    pub error: Option<String>,
    /// Set by the harness: the attempt line and its start (ms since the first agent start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<f64>,
    /// With --keep-transcripts: what the model saw, relative to the results directory (transcripts/…jsonl).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// Claude: the tool calls its permission check denied (its result's `permission_denials`), as `<tool>: <command or
    /// file>`, clipped. A denied call did nothing, whatever the agent then reports (a denied `cat >> f <<EOF …; echo`
    /// is a write that never happened). None for Codex, and for Claude runs without any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_denials: Option<Vec<String>>,
}

/// The git directories of a workspace that git writes to (`git merge`, `git commit`): the repository's common dir and
/// the workspace's own git dir (the same as the common dir in the main workspace). Codex's workspace-write sandbox
/// protects both unless they are given as writable directories.
pub fn git_writable_dirs(wt: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir"])
        .current_dir(wt)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let mut dirs: Vec<String> = Vec::new();
            for l in String::from_utf8_lossy(&o.stdout).split('\n').filter(|l| !l.is_empty()) {
                if !dirs.iter().any(|d| d == l) {
                    dirs.push(l.to_string());
                }
            }
            dirs
        }
        _ => Vec::new(), // not a git worktree: nothing for git to write
    }
}

/// The agent's command line. `git_dirs` (Codex): directories added to its sandbox's writable ones (git_writable_dirs).
pub fn agent_command(cfg: &AgentConfig, settings: Option<&str>, text: &str, git_dirs: &[String]) -> (&'static str, Vec<String>) {
    let mut a: Vec<String> = Vec::new();
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|x| x.to_string()));
    if cfg.agent != Agent::Codex {
        push(&["-p", text]);
        if cfg.keep_transcripts {
            push(&["--output-format", "stream-json", "--verbose"]);
        } else {
            push(&["--output-format", "json"]);
        }
        push(&["--model", &cfg.model]);
        if let Some(s) = settings {
            push(&["--settings", s]);
        }
        push(&["--setting-sources", "local", "--strict-mcp-config", "--disable-slash-commands"]);
        // With --keep-transcripts, Claude keeps its session file: what the hooks gave the model is only there (it is
        // copied next to the transcript, then removed).
        if !cfg.keep_transcripts {
            push(&["--no-session-persistence"]);
        }
        push(&["--permission-mode", "acceptEdits"]);
        push(&["--max-budget-usd", &js_num(cfg.budget_usd), "--allowedTools"]);
        push(&TOOLS);
        a.extend(cfg.extra_tools.iter().cloned());
        return ("claude", a);
    }
    push(&["exec", "--json", "--model", &cfg.model]);
    if !cfg.keep_transcripts {
        push(&["--ephemeral"]);
    }
    push(&["--ignore-rules", "--sandbox", "workspace-write"]);
    for d in git_dirs {
        push(&["--add-dir", d]);
    }
    push(&["-c", "approval_policy=\"never\"", "-c", "web_search=\"disabled\"", "-c", "skills.bundled.enabled=false", "--disable", "multi_agent"]);
    if settings.is_some() {
        push(&["--enable", "hooks", "--dangerously-bypass-hook-trust"]);
    } else {
        push(&["--disable", "hooks"]);
    }
    push(&[text]);
    ("codex", a)
}

fn user_codex_home() -> PathBuf {
    match std::env::var("CODEX_HOME") {
        Ok(h) if !h.is_empty() => PathBuf::from(h),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".codex"),
    }
}

/// A private CODEX_HOME: file credentials are copied, not symlinked (a token refresh must never write to the user's
/// CODEX_HOME), and mascc's hooks.json when the condition has hooks.
fn codex_home(settings: Option<&str>) -> Result<PathBuf, String> {
    let home = tempfile::Builder::new().prefix("mascc-live-codex-").tempdir().map_err(|e| e.to_string())?.keep();
    let made = (|| {
        let source = user_codex_home().join("auth.json");
        if source.exists() {
            fs::copy(&source, home.join("auth.json")).map_err(|e| e.to_string())?;
            fs::set_permissions(home.join("auth.json"), fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        } else if std::env::var("CODEX_API_KEY").map(|k| k.is_empty()).unwrap_or(true) {
            return Err(format!("Codex needs file credentials at {} (codex login with file storage), or CODEX_API_KEY", source.display()));
        }
        // Codex reads this user-layer file in exec mode; no project trust entries or project files are needed.
        if let Some(s) = settings {
            fs::copy(s, home.join("hooks.json")).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    match made {
        Ok(()) => Ok(home),
        Err(e) => {
            let _ = fs::remove_dir_all(&home);
            Err(e)
        }
    }
}

fn numeric_usage(v: Option<&Value>) -> Option<Map<String, Value>> {
    let o = v?.as_object()?;
    Some(o.iter().filter(|(_, x)| x.is_number()).map(|(k, x)| (k.clone(), x.clone())).collect())
}

/// What an agent's output reports: cost, tokens, native usage, turns, error.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parsed {
    pub cost_usd: Option<f64>,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
    pub cache_creation_tokens: f64,
    pub usage: Option<Map<String, Value>>,
    pub turns: Option<f64>,
    pub error: Option<String>,
    pub permission_denials: Option<Vec<String>>,
}

impl Parsed {
    /// Fill an agent run's measures from this.
    pub fn apply(&self, r: &mut AgentRun) {
        r.cost_usd = self.cost_usd;
        r.input_tokens = self.input_tokens;
        r.output_tokens = self.output_tokens;
        r.cache_read_tokens = self.cache_read_tokens;
        r.cache_creation_tokens = self.cache_creation_tokens;
        r.usage = self.usage.clone();
        r.turns = self.turns;
        r.error = self.error.clone();
        r.permission_denials = self.permission_denials.clone();
    }
}

fn usage_of(u: &Option<Map<String, Value>>, k: &str) -> f64 {
    u.as_ref().and_then(|m| m.get(k)).and_then(Value::as_f64).unwrap_or(0.0)
}

/// One of Claude's `permission_denials`: `<tool>: <command or file>`, clipped to 200.
fn denial(d: &Value) -> String {
    let tool = d.get("tool_name").and_then(Value::as_str).unwrap_or("?");
    let input = d.get("tool_input");
    let what = ["command", "file_path", "path"].iter().find_map(|k| input.and_then(|i| i.get(*k)).and_then(Value::as_str)).unwrap_or("");
    js_slice(&format!("{tool}: {what}"), 0, 200)
}

/// Parse an agent's output (Claude: the JSON result on the last line; Codex: its JSONL events). Err: not JSON.
pub fn parse_agent_output(agent: Agent, out: &str) -> Result<Parsed, String> {
    let mut r = Parsed::default();
    if agent == Agent::Claude {
        let last = out.trim().split('\n').next_back().filter(|l| !l.is_empty()).unwrap_or("{}");
        let j: Value = serde_json::from_str(last).map_err(|e| e.to_string())?;
        r.cost_usd = j.get("total_cost_usd").and_then(Value::as_f64);
        r.turns = j.get("num_turns").and_then(Value::as_f64);
        r.usage = numeric_usage(j.get("usage"));
        r.input_tokens = usage_of(&r.usage, "input_tokens");
        r.output_tokens = usage_of(&r.usage, "output_tokens");
        r.cache_read_tokens = usage_of(&r.usage, "cache_read_input_tokens");
        r.cache_creation_tokens = usage_of(&r.usage, "cache_creation_input_tokens");
        if j.get("is_error").is_some_and(|e| e.as_bool() == Some(true) || matches!(e, Value::Number(n) if n.as_f64() != Some(0.0)) || matches!(e, Value::String(s) if !s.is_empty())) {
            let text = j.get("result").and_then(Value::as_str).unwrap_or("error");
            r.error = Some(js_slice(text, 0, 300));
        }
        let denied: Vec<String> = j.get("permission_denials").and_then(Value::as_array).into_iter().flatten().map(denial).collect();
        r.permission_denials = (!denied.is_empty()).then_some(denied);
        let o = j.as_object();
        if !o.is_some_and(|o| o.contains_key("total_cost_usd") || o.contains_key("result") || o.contains_key("is_error")) {
            r.error = Some("no Claude JSON result".into());
        }
        return Ok(r);
    }
    let mut completed = false;
    for line in out.split('\n').filter(|l| !l.trim().is_empty()) {
        let event: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "turn.completed" {
            completed = true;
            r.turns = Some(r.turns.unwrap_or(0.0) + 1.0);
            if let Some(usage) = numeric_usage(event.get("usage")) {
                let acc = r.usage.get_or_insert_with(Map::new);
                for (k, v) in usage {
                    let sum = acc.get(&k).and_then(Value::as_f64).unwrap_or(0.0) + v.as_f64().unwrap_or(0.0);
                    acc.insert(k, mascc_stig_core::json::num(sum));
                }
            }
        }
        if ty == "turn.failed" {
            let m = event.get("error").and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("Codex turn failed");
            r.error = Some(js_slice(m, 0, 300));
        }
        // Stream errors can be followed by a successful retry. A completed turn is the success marker.
        if ty == "error" {
            r.error = Some(js_slice(event.get("message").and_then(Value::as_str).unwrap_or("Codex stream error"), 0, 300));
        }
        if ty == "turn.completed" {
            r.error = None;
        }
    }
    r.input_tokens = usage_of(&r.usage, "input_tokens");
    r.output_tokens = usage_of(&r.usage, "output_tokens");
    r.cache_read_tokens = usage_of(&r.usage, "cached_input_tokens");
    r.cache_creation_tokens = usage_of(&r.usage, "cache_write_input_tokens");
    if !completed && r.error.is_none() {
        r.error = Some("no Codex turn.completed event".into());
    }
    Ok(r)
}

/// Save a transcript without credentials; a redaction means a rollout held auth data, which it never should: say so.
fn keep(dest: &Path, text: &str, codex_home: Option<&Path>) -> Result<(), String> {
    let user = user_codex_home();
    let secrets = auth_secrets(&[codex_home, codex_home.map(|_| user.as_path())]);
    let (_, redacted) = save_transcript(dest, text, &secrets).map_err(|e| e.to_string())?;
    if redacted > 0 {
        eprintln!("warning: {redacted} credential string(s) redacted from {}", dest.display());
    }
    Ok(())
}

/// Where and as whom an agent process runs.
#[derive(Debug, Clone)]
pub struct AgentJob<'a> {
    /// MASCC_HOME of the run.
    pub home: &'a Path,
    /// mascc's hooks.json, or None for the controls.
    pub settings: Option<&'a str>,
    pub wt: &'a Path,
    pub task: i64,
    pub attempt: i64,
    pub kind: RunKind,
    pub text: &'a str,
    /// Where to keep what the model saw (with keep_transcripts).
    pub transcript: Option<&'a Path>,
    /// More environment, set last (a sandbox's: its MASCC_HOME and PATH).
    pub env: &'a [(String, String)],
}

/// Kill a process group (ESRCH: already gone).
fn kill_group(pid: u32, signal: i32) {
    // SAFETY: kill(2) with a negative pid signals the process group; no memory is shared.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

/// One process per task attempt, with a bounded lifetime and the same result shape for either CLI. The transcript
/// (with keep_transcripts): Codex's rollout files, copied out of its temporary CODEX_HOME before it is removed, or
/// Claude's stream-json.
pub fn run_agent(cfg: &AgentConfig, job: &AgentJob) -> AgentRun {
    let t0 = Instant::now();
    let agent = cfg.agent;
    let mut r = AgentRun { agent: Some(agent), task: job.task, attempt: job.attempt, kind: job.kind, ..AgentRun::default() };
    let mut isolated: Option<PathBuf> = None;
    let result: Result<(), String> = (|| {
        if agent == Agent::Codex {
            isolated = Some(codex_home(job.settings)?);
        }
        let dirs = if agent == Agent::Codex { git_writable_dirs(job.wt) } else { Vec::new() };
        let (command, args) = agent_command(cfg, job.settings, job.text, &dirs);
        let mut cmd = Command::new(command);
        cmd.args(&args).current_dir(job.wt).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }
        if let Some(h) = &isolated {
            cmd.env("CODEX_HOME", h);
        }
        cmd.env("MASCC_HOME", job.home)
            .env("MASCC_DAEMON", "off")
            .env("MASCC_TEST_TIERS", crate::tiers_env())
            .env("MASCC_TASK", format!("task-{}", job.task))
            .env("MASCC_AGENT", format!("t{}{}", job.task, if job.attempt != 0 { format!("r{}", job.attempt) } else { String::new() }))
            .env("PYTHONDONTWRITEBYTECODE", "1");
        let job_path = job.env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone());
        for (k, v) in job.env.iter().filter(|(k, _)| k != "PATH") {
            cmd.env(k, v);
        }
        let path = job_path.unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
        match &cfg.path_prefix {
            Some(p) => {
                cmd.env("PATH", format!("{}:{path}", p.display()));
            }
            None if !job.env.is_empty() => {
                cmd.env("PATH", path);
            }
            None => {}
        }
        // Its own process group: a timeout kills the whole group, including shell commands and hooks.
        cmd.process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let code = if e.kind() == std::io::ErrorKind::NotFound { "ENOENT" } else { "EACCES" };
                r.error = Some(format!("spawn {command} {code}"));
                r.exit = Some(-e.raw_os_error().unwrap_or(2));
                return Ok(());
            }
        };
        let pid = child.id();
        let mut so = child.stdout.take().expect("stdout");
        let mut se = child.stderr.take().expect("stderr");
        let out_t = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = so.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        });
        let err_t = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = se.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        });
        let deadline = t0 + Duration::from_millis(cfg.timeout_ms);
        let mut killed_at: Option<Instant> = None;
        let status = loop {
            if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
                break s;
            }
            let now = Instant::now();
            if killed_at.is_none() && now >= deadline {
                r.timed_out = true;
                kill_group(pid, libc::SIGTERM);
                killed_at = Some(now);
            }
            if killed_at.is_some_and(|k| now >= k + Duration::from_secs(1)) {
                kill_group(pid, libc::SIGKILL);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if r.timed_out {
            kill_group(pid, libc::SIGKILL); // what the group left behind
        }
        let out = out_t.join().unwrap_or_default();
        let err = err_t.join().unwrap_or_default();
        r.exit = status.code();
        if let (Some(t), true, Agent::Claude) = (job.transcript, cfg.keep_transcripts, agent) {
            if let Err(e) = keep(t, &out, None) {
                r.error = Some(format!("keeping the transcript: {e}"));
            }
            // Its session file has what the hooks gave the model (their additionalContext); stream-json has not.
            let home = cfg.env.iter().find(|(k, _)| k == "HOME").map(|(_, v)| PathBuf::from(v)).or_else(|| std::env::var_os("HOME").map(PathBuf::from));
            if let Some(f) = home.and_then(|h| crate::transcripts::claude_session_file(&h, &out)) {
                let dest = PathBuf::from(crate::transcripts::session_file_of(&t.to_string_lossy()));
                if let Err(e) = fs::read_to_string(&f).map_err(|e| e.to_string()).and_then(|text| keep(&dest, &text, None)) {
                    r.error = Some(format!("keeping the session file: {e}"));
                }
                let _ = fs::remove_file(&f);
            }
        }
        let own_error = r.error.clone();
        match parse_agent_output(agent, &out) {
            Ok(p) => {
                p.apply(&mut r);
                if own_error.is_some() {
                    r.error = own_error;
                }
            }
            Err(_) => {
                if r.error.is_none() {
                    let t = if err.is_empty() { out.clone() } else { err.clone() };
                    let t = js_slice_end(t.trim(), 300);
                    r.error = Some(if t.is_empty() { "no JSON result".into() } else { t });
                }
            }
        }
        if status.code() != Some(0) && r.error.is_none() {
            let what = status.code().map(|c| c.to_string()).unwrap_or_else(|| signal_name(status.signal().unwrap_or(0)));
            let t = if err.is_empty() { format!("agent exited {what}") } else { err };
            r.error = Some(js_slice_end(t.trim(), 300));
        }
        Ok(())
    })();
    if let Err(e) = result {
        r.error = Some(e);
    }
    if let (Some(home), Some(t), true) = (&isolated, job.transcript, cfg.keep_transcripts) {
        let text: Result<String, String> =
            rollout_files(home).iter().map(|f| fs::read_to_string(f).map_err(|e| e.to_string())).collect::<Result<Vec<_>, _>>().map(|v| v.concat());
        if let Err(e) = text.and_then(|text| keep(t, &text, Some(home))) {
            if r.error.is_none() {
                r.error = Some(format!("keeping the transcript: {e}"));
            }
        }
    }
    if let Some(home) = &isolated {
        let _ = fs::remove_dir_all(home);
    }
    r.ms = t0.elapsed().as_millis() as f64;
    r
}

fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGINT => "SIGINT".into(),
        n => format!("signal {n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// The tests that change this process's environment (PATH, CODEX_HOME) run one at a time.
    static ENV: Mutex<()> = Mutex::new(());

    /// The fake CLIs finish at once; the timeout is only for a fake that hangs (a CLI that starts slowly on a busy
    /// machine is not a timeout). `timeout_escalates_for_a_cli_that_ignores_sigterm` sets its own.
    fn cfg() -> AgentConfig {
        AgentConfig { agent: Agent::Codex, model: "test-model".into(), budget_usd: 0.5, timeout_ms: 120_000, ..AgentConfig::default() }
    }
    fn claude() -> AgentConfig {
        AgentConfig { agent: Agent::Claude, ..cfg() }
    }
    fn usage() -> Value {
        json!({"input_tokens": 321, "cached_input_tokens": 120, "cache_write_input_tokens": 20, "output_tokens": 45, "reasoning_output_tokens": 12})
    }
    fn events() -> Vec<Value> {
        vec![json!({"type": "thread.started", "thread_id": "test"}), json!({"type": "turn.started"}), json!({"type": "turn.completed", "usage": usage()})]
    }
    fn jsonl(xs: &[Value]) -> String {
        xs.iter().map(|x| serde_json::to_string(x).unwrap()).collect::<Vec<_>>().join("\n") + "\n"
    }
    fn pos(args: &[String], x: &str) -> usize {
        args.iter().position(|a| a == x).unwrap_or_else(|| panic!("{x} in {args:?}"))
    }

    // TS: 'both commands preserve model and prompt; only Claude accepts a dollar budget and tool allowlist'
    #[test]
    fn both_commands_preserve_model_and_prompt() {
        let text = "the task's prompt";
        let (c, a) = agent_command(&cfg(), Some("hooks.json"), text, &[]);
        assert_eq!(c, "codex");
        assert_eq!(a[0], "exec");
        assert!(a.contains(&"--json".into()) && a.contains(&"--ephemeral".into()));
        assert!(a.contains(&"--dangerously-bypass-hook-trust".into()));
        assert_eq!(a[pos(&a, "--sandbox") + 1], "workspace-write");
        assert_eq!(a[pos(&a, "--model") + 1], "test-model");
        assert_eq!(a.last().unwrap(), text);
        assert!(!a.contains(&"--max-budget-usd".into()) && !a.contains(&"--allowedTools".into()));
        let (c, a) = agent_command(&claude(), Some("hooks.json"), text, &[]);
        assert_eq!(c, "claude");
        assert_eq!(a[pos(&a, "--max-budget-usd") + 1], "0.5");
        assert!(a.contains(&"--allowedTools".into()) && a.contains(&"Bash(python3:*)".into()));
        // Version 2: the harmless programs whose denials filled the 2026-11-23 sweep's transcripts.
        for t in ["Bash(echo:*)", "Bash(printf:*)", "Bash(test:*)", "Bash(true:*)", "Bash(wc:*)", "Bash(sort:*)", "Bash(git show:*)"] {
            assert!(a.contains(&t.into()), "{t}");
        }
        assert!(a.contains(&"--settings".into()) && a.contains(&"hooks.json".into()));
        assert!(!agent_command(&claude(), None, text, &[]).1.contains(&"--settings".into()));
        assert_eq!(agent_command(&claude(), None, "x", &[]).1[..4], ["-p", "x", "--output-format", "json"]);
        // Its session file is kept only with --keep-transcripts (what the hooks gave the model is there).
        assert!(agent_command(&claude(), None, "x", &[]).1.contains(&"--no-session-persistence".into()));
        let kept = AgentConfig { keep_transcripts: true, ..claude() };
        let a = agent_command(&kept, None, "x", &[]).1;
        assert!(!a.contains(&"--no-session-persistence".into()) && a.contains(&"stream-json".into()));
    }

    fn git(cwd: &Path, args: &[&str]) {
        let o = Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// A repository with one linked workspace: (main, wt, common dir, the workspace's own git dir).
    fn linked_workspace(base: &Path) -> (PathBuf, PathBuf, String, String) {
        let main = base.join("main");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]);
        let wt = base.join("wt");
        git(&main, &["worktree", "add", "-q", "-b", "wt", &wt.to_string_lossy()]);
        let common = main.canonicalize().unwrap().join(".git");
        let own = common.join("worktrees").join("wt");
        (main, wt, common.to_string_lossy().into_owned(), own.to_string_lossy().into_owned())
    }

    // TS: 'Codex in a linked workspace may write the git common dir and the workspace's own git dir (--add-dir); nothing else changes'
    #[test]
    fn codex_in_a_linked_workspace_may_write_its_git_dirs() {
        let base = tempfile::Builder::new().prefix("mascc-live-agent-git-").tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let (main, wt, common, own) = linked_workspace(&base_path);
        assert_eq!(git_writable_dirs(&wt), [common.clone(), own.clone()]);
        assert_eq!(git_writable_dirs(&main), std::slice::from_ref(&common), "the main workspace: one dir");
        let plain_dir = base_path.join("plain");
        fs::create_dir_all(&plain_dir).unwrap();
        assert!(git_writable_dirs(&plain_dir).is_empty() || !plain_dir.starts_with("/"), "not a repository");
        let plain = agent_command(&cfg(), Some("hooks.json"), "task", &[]).1;
        let args = agent_command(&cfg(), Some("hooks.json"), "task", &git_writable_dirs(&wt)).1;
        let at = pos(&args, "--sandbox");
        assert_eq!(args[at..at + 6], ["--sandbox".to_string(), "workspace-write".into(), "--add-dir".into(), common.clone(), "--add-dir".into(), own.clone()]);
        let rest: Vec<String> = args.iter().filter(|a| **a != "--add-dir" && **a != common && **a != own).cloned().collect();
        assert_eq!(rest, plain, "the rest of the sandbox is the same");
        assert_eq!(agent_command(&claude(), None, "task", &[common]).1, agent_command(&claude(), None, "task", &[]).1, "Claude: unchanged");
    }

    // TS: 'uninstrumented conditions disable Codex hooks even if project hooks exist'
    #[test]
    fn uninstrumented_conditions_disable_codex_hooks() {
        let a = agent_command(&cfg(), None, "task", &[]).1;
        let first = pos(&a, "--disable");
        let second = first + 1 + a[first + 1..].iter().position(|x| x == "--disable").unwrap();
        assert_eq!(a[second + 1], "hooks");
        assert!(!a.contains(&"--dangerously-bypass-hook-trust".into()) && !a.contains(&"--enable".into()));
    }

    // TS: 'Codex JSONL preserves native usage, cached and reasoning tokens, and unknown dollar cost'
    #[test]
    fn codex_jsonl_preserves_native_usage() {
        let r = parse_agent_output(Agent::Codex, &jsonl(&events())).unwrap();
        assert_eq!(r.error, None);
        assert_eq!(r.cost_usd, None);
        assert_eq!((r.input_tokens, r.cache_read_tokens, r.cache_creation_tokens, r.output_tokens), (321.0, 120.0, 20.0, 45.0));
        assert_eq!(r.turns, Some(1.0));
        assert_eq!(Value::Object(r.usage.unwrap()), usage());
        let mut twice = events();
        twice.push(json!({"type": "turn.completed", "usage": usage()}));
        let t = parse_agent_output(Agent::Codex, &jsonl(&twice)).unwrap();
        assert_eq!(t.turns, Some(2.0));
        assert_eq!(t.usage.unwrap()["reasoning_output_tokens"], json!(24));
        let absent = parse_agent_output(Agent::Codex, &jsonl(&[json!({"type": "turn.completed"})])).unwrap();
        assert_eq!(absent.usage, None, "missing usage is not reported as measured zero");
    }

    // TS: 'Codex failed or incomplete streams cannot be integrated as successful runs'
    #[test]
    fn codex_failed_or_incomplete_streams() {
        let err = |xs: &[Value]| parse_agent_output(Agent::Codex, &jsonl(xs)).unwrap().error;
        assert!(err(&[json!({"type": "turn.started"})]).unwrap().contains("no Codex turn.completed"));
        assert!(err(&[json!({"type": "turn.failed", "error": {"message": "denied"}})]).unwrap().contains("denied"));
        assert!(err(&[json!({"type": "error", "message": "connection lost"})]).unwrap().contains("connection lost"));
        let mut retry = vec![json!({"type": "error", "message": "retrying"})];
        retry.extend(events());
        assert_eq!(err(&retry), None);
        let mut terminal = events();
        terminal.push(json!({"type": "error", "message": "terminal error"}));
        assert_eq!(err(&terminal).as_deref(), Some("terminal error"));
        assert!(parse_agent_output(Agent::Codex, "not JSON").is_err());
    }

    // TS: 'Claude keeps its token, cost and error reporting'
    #[test]
    fn claude_keeps_its_token_cost_and_error_reporting() {
        let out = json!({"total_cost_usd": 0.042, "num_turns": 7, "usage": {"input_tokens": 11, "output_tokens": 22, "cache_read_input_tokens": 33, "cache_creation_input_tokens": 44}});
        let r = parse_agent_output(Agent::Claude, &out.to_string()).unwrap();
        assert_eq!(r.cost_usd, Some(0.042));
        assert_eq!(r.turns, Some(7.0));
        assert_eq!((r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_creation_tokens), (11.0, 22.0, 33.0, 44.0));
        assert_eq!(parse_agent_output(Agent::Claude, r#"{"is_error":true,"result":"budget exceeded"}"#).unwrap().error.as_deref(), Some("budget exceeded"));
        assert!(parse_agent_output(Agent::Claude, "").unwrap().error.unwrap().contains("no Claude JSON result"));
        assert_eq!(r.permission_denials, None);
    }

    // The delay sweep's missing feature (delay-claude, warn+check seed 2, delay 0, t2): Claude's permission check denied
    // `cat >> pkg/m10.py <<'EOF' …; echo "exit=$?"` (the `echo` wasn't allowed), so feat2_10 was never written, and the
    // agent reported all five modules done. The denial is in the result; the run keeps it.
    #[test]
    fn claude_permission_denials_are_kept() {
        let out = json!({"total_cost_usd": 0.01, "num_turns": 3, "permission_denials": [
            {"tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "cat >> pkg/m10.py <<'EOF'\ndef feat2_10(x): ...\nEOF\necho \"exit=$?\"", "description": "Add"}},
            {"tool_name": "Write", "tool_use_id": "t2", "tool_input": {"file_path": "/w/pkg/m11.py", "content": "x"}},
        ]});
        let p = parse_agent_output(Agent::Claude, &out.to_string()).unwrap();
        let denied = p.permission_denials.clone().unwrap();
        assert_eq!(denied.len(), 2);
        assert!(denied[0].starts_with("Bash: cat >> pkg/m10.py <<'EOF'"), "{denied:?}");
        assert_eq!(denied[1], "Write: /w/pkg/m11.py");
        let mut r = AgentRun::default();
        p.apply(&mut r);
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["permissionDenials"].as_array().map(Vec::len), Some(2));
        assert!(serde_json::to_value(AgentRun::default()).unwrap().get("permissionDenials").is_none());
    }

    /// Fake CLIs (python3 scripts) exercise the real process, environment, timeout and cleanup paths without a model
    /// call: (dir, the user's CODEX_HOME, the hooks file).
    fn fixture(body: &str, f: impl FnOnce(&Path, &Path, &str)) {
        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::Builder::new().prefix("mascc-live-agent-test-").tempdir().unwrap();
        let d = dir.path().canonicalize().unwrap();
        let saved: Vec<(&str, Option<String>)> = ["PATH", "CODEX_HOME", "MASCC_CODEX_TEST_REPORT"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        let bin = d.join("bin");
        let source = d.join("source");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("auth.json"), r#"{"test":"original"}"#).unwrap();
        fs::set_permissions(source.join("auth.json"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(source.join("config.toml"), "model = \"must-not-be-loaded\"").unwrap();
        let settings = d.join("mascc-hooks.json");
        fs::write(&settings, r#"{"hooks":{"SessionStart":[]}}"#).unwrap();
        let python = which("python3");
        fs::write(bin.join("codex"), format!("#!{python}\n{body}")).unwrap();
        fs::set_permissions(bin.join("codex"), fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY (edition 2021: set_var is safe): the ENV lock keeps these tests from running at once.
        std::env::set_var("PATH", format!("{}:{}", bin.display(), saved[0].1.clone().unwrap_or_default()));
        std::env::set_var("CODEX_HOME", &source);
        std::env::set_var("MASCC_CODEX_TEST_REPORT", d.join("report.json"));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&d, &source, &settings.to_string_lossy())));
        for (k, v) in &saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        if let Err(e) = outcome {
            std::panic::resume_unwind(e);
        }
        assert_eq!(fs::read_to_string(source.join("auth.json")).unwrap(), r#"{"test":"original"}"#);
        let mut names: Vec<String> = fs::read_dir(&source).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["auth.json", "config.toml"]);
    }

    fn which(p: &str) -> String {
        std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|d| d.join(p)).find(|f| f.is_file()).unwrap().to_string_lossy().into_owned()
    }

    fn fake() -> String {
        format!(
            r#"import json, os, sys
home = os.environ['CODEX_HOME']
json.dump({{'home': home, 'files': os.listdir(home), 'cwd': os.getcwd(), 'mode': os.stat(os.path.join(home, 'auth.json')).st_mode & 0o777,
  'args': sys.argv[1:], 'auth': open(os.path.join(home, 'auth.json')).read(), 'hooks': os.path.exists(os.path.join(home, 'hooks.json')),
  'masccHome': os.environ.get('MASCC_HOME'), 'task': os.environ.get('MASCC_TASK'), 'agent': os.environ.get('MASCC_AGENT')}},
  open(os.environ['MASCC_CODEX_TEST_REPORT'], 'w'))
open(os.path.join(home, 'auth.json'), 'w').write('refreshed-in-private-copy')
sys.stdout.write({})
sys.stdout.flush()
"#,
            serde_json::to_string(&jsonl(&events())).unwrap()
        )
    }

    fn report(dir: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(dir.join("report.json")).unwrap()).unwrap()
    }

    fn job<'a>(home: &'a Path, settings: Option<&'a str>, wt: &'a Path, attempt: i64, kind: RunKind, transcript: Option<&'a Path>) -> AgentJob<'a> {
        AgentJob { home, settings, wt, task: 3, attempt, kind, text: "task prompt", transcript, env: &[] }
    }

    // TS: 'Codex gets a private credential copy, mascc hooks and identity; temporary state is removed'
    #[test]
    fn codex_gets_a_private_credential_copy_hooks_and_identity() {
        fixture(&fake(), |dir, source, settings| {
            let r = run_agent(&cfg(), &job(Path::new("mascc-state"), Some(settings), dir, 1, RunKind::Repair, None));
            assert_eq!(r.exit, Some(0));
            assert_eq!(r.error, None);
            assert_eq!(Value::Object(r.usage.unwrap()), usage());
            let rep = report(dir);
            assert_ne!(rep["home"], json!(source.to_string_lossy()));
            assert_eq!(rep["auth"], json!(r#"{"test":"original"}"#));
            assert_eq!(rep["mode"], json!(0o600));
            assert_eq!(rep["hooks"], json!(true));
            assert!(!rep["files"].as_array().unwrap().contains(&json!("config.toml")));
            assert_eq!(rep["cwd"], json!(dir.to_string_lossy()));
            assert_eq!(rep["masccHome"], json!("mascc-state"));
            assert_eq!(rep["task"], json!("task-3"));
            assert_eq!(rep["agent"], json!("t3r1"));
            assert!(!Path::new(rep["home"].as_str().unwrap()).exists());
        });
    }

    // TS: 'Codex without mascc has no hooks in its isolated home'
    #[test]
    fn codex_without_mascc_has_no_hooks() {
        fixture(&fake(), |dir, _, _| {
            let r = run_agent(&cfg(), &job(Path::new("unused"), None, dir, 0, RunKind::Initial, None));
            assert_eq!(r.error, None);
            let rep = report(dir);
            assert_eq!(rep["hooks"], json!(false));
            let args = rep["args"].as_array().unwrap();
            assert!(args.contains(&json!("--disable")) && !args.contains(&json!("--dangerously-bypass-hook-trust")));
            assert!(!Path::new(rep["home"].as_str().unwrap()).exists());
        });
    }

    // TS: 'a CLI nonzero exit is a failure even after a completed event'
    #[test]
    fn a_nonzero_exit_is_a_failure_even_after_a_completed_event() {
        fixture(&(fake() + "sys.exit(3)\n"), |dir, _, _| {
            let r = run_agent(&cfg(), &job(Path::new("unused"), None, dir, 0, RunKind::Initial, None));
            assert_eq!(r.exit, Some(3));
            assert!(r.error.as_deref().unwrap().contains("exited 3"), "{:?}", r.error);
            assert_eq!(Value::Object(r.usage.unwrap()), usage());
        });
    }

    // TS: 'missing executables report an agent failure instead of crashing the harness'
    #[test]
    fn missing_executables_report_an_agent_failure() {
        fixture(&fake(), |dir, _, _| {
            std::env::set_var("PATH", dir.join("missing"));
            let r = run_agent(&cfg(), &job(Path::new("unused"), None, dir, 0, RunKind::Initial, None));
            assert!(r.error.as_deref().unwrap().contains("ENOENT"), "{:?}", r.error);
            assert_eq!(r.exit, Some(-2));
        });
    }

    // TS: 'timeout escalates for a CLI that ignores SIGTERM, and removes its credentials'
    // The CLI ignores SIGTERM from its first instruction (a shell's trap, inherited by the Python it execs), so the
    // run can only end by the SIGKILL that follows the timeout's SIGTERM: the exit by SIGKILL is the escalation, on a
    // busy machine too. The timeout (5 s) leaves the fake time to start and write its report. The time bound is an
    // upper bound only: the timeout, the second before SIGKILL, and slack for a loaded machine; without the
    // escalation the run would never end.
    #[test]
    fn timeout_escalates_for_a_cli_that_ignores_sigterm() {
        let body = fake() + "import signal, time\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\nwhile True: time.sleep(10)\n";
        fixture(&body, |dir, _, _| {
            let bin = dir.join("bin");
            fs::rename(bin.join("codex"), bin.join("codex.py")).unwrap();
            fs::write(bin.join("codex"), format!("#!/bin/sh\ntrap '' TERM\nexec '{}' '{}' \"$@\"\n", which("python3"), bin.join("codex.py").display())).unwrap();
            fs::set_permissions(bin.join("codex"), fs::Permissions::from_mode(0o755)).unwrap();
            let r = run_agent(&AgentConfig { timeout_ms: 5_000, ..cfg() }, &job(Path::new("unused"), None, dir, 0, RunKind::Initial, None));
            assert!(r.timed_out);
            assert_eq!(r.exit, None, "ended by a signal");
            assert!(r.error.as_deref().unwrap_or("").contains("SIGKILL"), "{:?}", r.error);
            assert!(r.ms >= 6_000.0, "SIGKILL comes a second after the timeout's SIGTERM: {} ms", r.ms);
            assert!(r.ms < 30_000.0, "timeout took {} ms", r.ms);
            assert!(!Path::new(report(dir)["home"].as_str().unwrap()).exists());
        });
    }

    /// The fake CLI, writing a rollout as Codex 0.163 does without --ephemeral: a hook's context is a developer message.
    const ROLLOUT: &str = r#"
day = os.path.join(home, 'sessions', '2026', '11', '07')
os.makedirs(day, exist_ok=True)
line = lambda x: json.dumps(x) + '\n'
open(os.path.join(day, 'rollout-2026-11-07T18-13-32-test.jsonl'), 'w').write(
  line({'type': 'session_meta', 'payload': {'id': 'test', 'original': original, 'refreshed': open(os.path.join(home, 'auth.json')).read()}}) +
  line({'type': 'response_item', 'payload': {'type': 'message', 'role': 'developer', 'content': [{'type': 'input_text', 'text': 'mascc: h0 changed'}],
    'internal_chat_message_metadata_passthrough': {'content_item_kinds': ['hooks.additional_context']}}}))
"#;

    // TS: '--keep-transcripts: Codex runs without --ephemeral and its rollout is copied out of the temporary CODEX_HOME, without credentials'
    #[test]
    fn keep_transcripts_copies_the_codex_rollout_without_credentials() {
        let secret = "sk-test-0123456789abcdefghijklmnop";
        let refresh = "open(os.path.join(home, 'auth.json'), 'w').write('refreshed-in-private-copy')";
        let refreshing = fake().replace(
            refresh,
            "original = open(os.path.join(home, 'auth.json')).read(); open(os.path.join(home, 'auth.json'), 'w').write(json.dumps({'tokens': {'access_token': 'sk-refreshed-0123456789abcdefghij'}}))",
        );
        assert_ne!(refreshing, fake());
        fixture(&(refreshing + ROLLOUT), |dir, source, settings| {
            fs::write(source.join("auth.json"), json!({"tokens": {"access_token": secret}}).to_string()).unwrap();
            let dest = dir.join("results/transcripts/warn-seed1-t3-0.jsonl");
            let r = run_agent(&AgentConfig { keep_transcripts: true, ..cfg() }, &job(Path::new("mascc-state"), Some(settings), dir, 0, RunKind::Initial, Some(&dest)));
            assert_eq!(r.error, None);
            let rep = report(dir);
            assert!(!rep["args"].as_array().unwrap().contains(&json!("--ephemeral")));
            let kept = fs::read_to_string(&dest).unwrap();
            assert!(kept.contains("hooks.additional_context") && kept.contains("mascc: h0 changed"));
            assert!(!kept.contains(secret) && !kept.contains("sk-refreshed-0123456789abcdefghij"), "auth data never reaches the results");
            assert!(kept.contains("[auth redacted]"));
            assert!(!Path::new(rep["home"].as_str().unwrap()).exists());
            fs::write(source.join("auth.json"), r#"{"test":"original"}"#).unwrap();
        });
        // Without the flag: --ephemeral, and nothing is kept even with a destination.
        fixture(&(fake() + "original = None\n" + ROLLOUT), |dir, _, settings| {
            let dest = dir.join("kept.jsonl");
            run_agent(&cfg(), &job(Path::new("mascc-state"), Some(settings), dir, 0, RunKind::Initial, Some(&dest)));
            assert!(report(dir)["args"].as_array().unwrap().contains(&json!("--ephemeral")));
            assert!(!dest.exists());
        });
    }
}
