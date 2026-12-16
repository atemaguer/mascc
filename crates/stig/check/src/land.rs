//! The landing check: `mascc land`
//! integrates a transaction into the target only if it passes the commit rule:
//!   1. validation: no finding of a rule at "error" (gate::validate_work);
//!   2. a clean merge (or rebase) onto the current target in a throwaway candidate workspace;
//!   3. landing.setup, landing.checks and the accumulated acceptance checks pass on the candidate.
//!
//! Then the target is advanced with a compare-and-swap from the validated tip, through the workspace kind's target
//! (mascc-stig-core [`Target`]; for `git-worktree`: `update-ref <new> <old>`, with the checkout that has the target checked
//! out moved along for the files the landing changes). If another landing moved the target in the meantime, the whole landing runs again
//! from the validation: `land` is the serialized commit point.
//!
//! Also the SDK's landing adapters (`land_txn`, `close_txn`, `prepare_txn`, `abort_txn`), as library functions, and
//! `adopt_detached` and `workspace_base`.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mascc_stig_core::clock::now_ms;
use mascc_stig_core::policy::format_duration;
use mascc_stig_core::rules::{apply_rules, blocks, direction_on, level_of, rule_on};
use mascc_stig_core::{Finding, Policy, Severity, TxnRow};
use mascc_stig_git::git::{changed_files, commits_between, git, git_maybe, merge_base, rev_parse, GitError};
use mascc_stig_core::workspace::{Swap, Target, GIT_WORKTREE};
use mascc_stig_git::target::{foreign_base, ForeignBase};
use mascc_stig_lang::parse::parse_scope;
use mascc_stig_store::land::{accumulated_checks as stored_checks, add_gate_check, insert_commit_rec, set_txn_branch, CommitRec};
use mascc_stig_store::Store;
use serde_json::{json, Map, Value};

use crate::breakscallers::{breaks_callers_findings, broken_callers};
use crate::breaksrefs::{breaks_references_findings, broken_references};
use crate::check::{check_txn, policy_for, SiModes, TxnReport};
use crate::checkpoints::attribute;
use crate::contention::{
    active_reservations, deferral_streak_start, dirty_read_wait, release_reservations, reserve_if_starving, task_key_of, would_deadlock, DirtyReadWait,
    LandCause,
};
use crate::gate::{blocking_findings, resting_finding, validate_work, WorkOpts};
use crate::landable::{build_landable, units_of, BuildOpts, Built, Unit};
use crate::notify::{enqueue_finding_notifications, NotifyOpts};
use crate::peek::{seen_how, tag_source, untag, wait_text, PeekSource};
use crate::prepared::prepared_state;
use crate::refresh::refresh_mode;
use crate::resting::{check_resting, RestingOpts};
use crate::selective::{select_checkpoints, Selection};
use crate::workspaces;
use crate::wwsymbols::merge_concurrent_additions;
use crate::{Db, Error, RepoContext, Result};

/// landing.scope: maximal: at most this many check failures are answered by inferring a group (each costs a check run).
const MAX_GROUP_ROUNDS: usize = 3;

/// One landing check's run.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckRun {
    pub command: String,
    /// 'setup' | 'policy' | 'accumulated' | 'accept'
    pub source: &'static str,
    pub ok: bool,
    pub code: Option<i32>,
    pub ms: i64,
    /// Killed at landing.timeout (then ok is false).
    pub timed_out: bool,
    /// The last ~2 KB of combined output.
    pub output: String,
}

impl CheckRun {
    /// As JSON; `output` false: as `commit_rec.checks_json` keeps it.
    pub fn to_json(&self, output: bool) -> Value {
        let mut o = Map::new();
        o.insert("command".into(), json!(self.command));
        o.insert("source".into(), json!(self.source));
        o.insert("ok".into(), json!(self.ok));
        o.insert("code".into(), json!(self.code));
        o.insert("ms".into(), json!(self.ms));
        if self.timed_out {
            o.insert("timedOut".into(), json!(true));
        }
        if output {
            o.insert("output".into(), json!(self.output));
        }
        Value::Object(o)
    }
}

/// A checkpoint held back from a partial landing, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub commit: String,
    pub subject: String,
    pub why: String,
}

/// The work was prepared (mascc prepare): against which tip, and whether the target moved since.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedInfo {
    pub base: Option<String>,
    pub moved: bool,
}

/// What a landing decided (src/gate.ts LandResult).
#[derive(Debug, Clone)]
pub struct LandResult {
    pub txn_id: i64,
    pub branch: Option<String>,
    pub target: String,
    /// 'landed' | 'rejected' | 'would-land' | 'deferred' | 'partial'
    pub result: &'static str,
    pub reason: Option<String>,
    /// Findings that blocked landing.
    pub blocking: Vec<Finding>,
    pub below_threshold: usize,
    /// The findings below the threshold (rules at "warn"): shown by `mascc land`, one line each; not in the JSON,
    /// which has their count (`belowThreshold`).
    pub warnings: Vec<Finding>,
    pub checks: Vec<CheckRun>,
    pub attempts: i64,
    /// Target tip the (last) candidate was built on, and the candidate commit.
    pub target_tip: Option<String>,
    pub candidate: Option<String>,
    pub notified: i64,
    /// Deferred: the open transactions this one waits for.
    pub waits_for: Vec<i64>,
    /// Rejected: files reserved for this transaction's task (starvation guard).
    pub reserved: Vec<String>,
    /// Partial: the branch commits that landed, and those held back with why.
    pub landed_checkpoints: Vec<String>,
    pub held: Vec<Held>,
    /// Files whose merge conflicts were only concurrent additions of new definitions, resolved by keeping both.
    pub resolved: Vec<String>,
    /// landing.reads: read-set: (linesChecked, uses) on the (last) candidate.
    pub read_version: Option<(i64, i64)>,
    /// A detached-HEAD workspace was put on this branch to land.
    pub adopted: Option<String>,
    /// Rejected: the workspace started from history the target doesn't have.
    pub foreign_base: Option<ForeignBase>,
    /// A probe with skip_checks: landing.setup, landing.checks and accumulated checks didn't run.
    pub checks_skipped: bool,
    /// The target tips the work was validated against, one per attempt.
    pub validated_at: Vec<String>,
    pub prepared: Option<PreparedInfo>,
    /// Landed (or partial), but the store didn't take what follows the target's move: one sentence each.
    pub unrecorded: Vec<String>,
    /// No hook and no SDK observation saw this work (it was judged from its diff alone): its reads are unknown, so
    /// stale reads were not checked. Said once, in the result.
    pub uncaptured: bool,
    /// Rejected because the workspace's git link is broken: how; `reason` is the sentence.
    pub workspace_broken: Option<&'static str>,
    /// Rejected: the checkpoints that could land without the held ones failed a check of the candidate that the whole
    /// branch passes (a partial landing would have broken the target where the whole branch doesn't). The checkpoints
    /// that hold the whole branch back, with why: the landing offers the whole branch once they are resolved.
    pub whole_branch: Option<Vec<Held>>,
    /// The work had landed already when this landing was asked for (by another caller, or by mascc's own automatic
    /// landing): `result` is `landed`, and this says by whom, when and as which commit ([`already_landed`]).
    pub already: Option<AlreadyLanded>,
}

/// Who landed work that a later landing found landed already, when, and as which commit of the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlreadyLanded {
    /// `mascc land`, `commit()`, or `mascc's automatic landing (automation.landing: on-turn)`.
    pub by: String,
    /// When it landed (epoch ms).
    pub at: Option<i64>,
    /// The commit it landed as (the candidate the target moved to).
    pub commit: Option<String>,
}

impl LandResult {
    fn new(txn: &TxnRow, target: &str, attempt: i64) -> LandResult {
        LandResult {
            txn_id: txn.id,
            branch: txn.branch.clone(),
            target: target.into(),
            result: "rejected",
            reason: None,
            blocking: vec![],
            below_threshold: 0,
            warnings: vec![],
            checks: vec![],
            attempts: attempt - 1,
            target_tip: None,
            candidate: None,
            notified: 0,
            waits_for: vec![],
            reserved: vec![],
            landed_checkpoints: vec![],
            held: vec![],
            resolved: vec![],
            read_version: None,
            adopted: None,
            foreign_base: None,
            checks_skipped: false,
            validated_at: vec![],
            prepared: None,
            unrecorded: vec![],
            uncaptured: false,
            workspace_broken: None,
            whole_branch: None,
            already: None,
        }
    }

    /// One sentence a harness can show a person as it is: what happened, and for work that did not land, the main
    /// reason (the most severe blocking finding, else the first failed check, else `reason`), with how many more.
    pub fn summary(&self) -> String {
        let t = &self.target;
        // A broken workspace: its sentence says what is wrong, and that mascc can't land it.
        if let (Some(_), Some(r)) = (self.workspace_broken, &self.reason) {
            return r.clone();
        }
        match self.result {
            "landed" => match &self.already {
                Some(a) => format!("The changes were already in {t}: {} landed them.", a.by),
                None => format!("The changes landed in {t}."),
            },
            "would-land" if self.checks_skipped => format!("The changes would land in {t} (its checks did not run yet)."),
            "would-land" => format!("The changes would land in {t}."),
            "partial" => {
                let why = self.held.first().map(|h| format!(" ({})", first_sentence(&h.why))).unwrap_or_default();
                format!("Part of the changes landed in {t}: {} landed, {} held back{why}.", plural(self.landed_checkpoints.len(), "commit"), self.held.len())
            }
            "rejected" if self.whole_branch.is_some() => {
                let why = self.whole_branch.iter().flatten().next().map(|h| format!(" ({})", first_sentence(&h.why))).unwrap_or_default();
                format!("The changes were not landed in {t}: the part that could land alone fails its check there, and the whole branch passes it; the whole branch is held back by {}{why}.", plural(self.whole_branch.as_ref().map_or(0, Vec::len), "commit"))
            }
            "deferred" => format!("The changes are waiting to land in {t}: {}.", first_sentence(self.reason.as_deref().unwrap_or("other work lands first"))),
            _ => {
                let failed: Vec<&CheckRun> = self.checks.iter().filter(|c| !c.ok).collect();
                let mut reasons: Vec<String> = self.blocking.iter().map(|f| {
                    let m = first_sentence(&f.message);
                    match &f.path {
                        Some(p) if !m.contains(p.as_str()) => format!("{p}: {m}"),
                        _ => m,
                    }
                }).collect();
                reasons.extend(failed.iter().map(|c| match c.source {
                    "markers" => format!("they contain conflict markers ({})", first_sentence(c.output.lines().next().unwrap_or("").trim())),
                    _ if c.timed_out => format!("`{}` ran out of time on the changes merged with {t}", c.command),
                    _ => format!("`{}` failed on the changes merged with {t}", c.command),
                }));
                let main = reasons.first().cloned().unwrap_or_else(|| first_sentence(self.reason.as_deref().unwrap_or("the landing check failed")));
                let more = match reasons.len().saturating_sub(1) {
                    0 => String::new(),
                    n => format!(" (and {n} more {})", if n == 1 { "problem" } else { "problems" }),
                };
                format!("The changes were not landed in {t}: {main}{more}.")
            }
        }
    }

    /// As `mascc land --json` prints it (src/gate.ts LandResult, as JSON.stringify writes it).
    pub fn to_json(&self) -> Value {
        self.json(false)
    }

    /// The SDK's land result (src/sdk.ts publicLandResult): no `checksSkipped`, findings without `callIds`.
    pub fn public_json(&self) -> Value {
        self.json(true)
    }

    fn json(&self, public: bool) -> Value {
        let finding = |f: &Finding| {
            let mut v = f.to_json();
            if public {
                v.as_object_mut().unwrap().shift_remove("callIds");
            }
            v
        };
        let mut o = Map::new();
        o.insert("txnId".into(), json!(self.txn_id));
        o.insert("branch".into(), json!(self.branch));
        o.insert("target".into(), json!(self.target));
        o.insert("result".into(), json!(self.result));
        o.insert("reason".into(), json!(self.reason));
        o.insert("summary".into(), json!(self.summary()));
        o.insert("blocking".into(), Value::Array(self.blocking.iter().map(finding).collect()));
        o.insert("belowThreshold".into(), json!(self.below_threshold));
        o.insert("checks".into(), Value::Array(self.checks.iter().map(|c| c.to_json(true)).collect()));
        o.insert("attempts".into(), json!(self.attempts));
        o.insert("targetTip".into(), json!(self.target_tip));
        o.insert("candidate".into(), json!(self.candidate));
        o.insert("notified".into(), json!(self.notified));
        o.insert("resolved".into(), json!(self.resolved));
        o.insert("waitsFor".into(), json!(self.waits_for));
        o.insert("reserved".into(), json!(self.reserved));
        o.insert("landedCheckpoints".into(), json!(self.landed_checkpoints));
        o.insert("held".into(), Value::Array(self.held.iter().map(|h| json!({ "commit": h.commit, "subject": h.subject, "why": h.why })).collect()));
        o.insert("validatedAt".into(), json!(self.validated_at));
        if let Some((lines, uses)) = self.read_version {
            o.insert("readVersion".into(), json!({ "linesChecked": lines, "uses": uses }));
        }
        if let Some(a) = &self.adopted {
            o.insert("adopted".into(), json!(a));
        }
        if let Some(f) = &self.foreign_base {
            o.insert("foreignBase".into(), serde_json::to_value(f).unwrap_or(Value::Null));
        }
        if self.checks_skipped && !public {
            o.insert("checksSkipped".into(), json!(true));
        }
        if let Some(p) = &self.prepared {
            o.insert("prepared".into(), json!({ "base": p.base, "moved": p.moved }));
        }
        if !self.unrecorded.is_empty() {
            o.insert("unrecorded".into(), json!(self.unrecorded));
        }
        if self.uncaptured {
            o.insert("readsRecorded".into(), json!(false));
        }
        if let Some(why) = self.workspace_broken {
            o.insert("workspaceBroken".into(), json!({ "code": workspaces::Broken::CODE, "why": why }));
        }
        if let Some(held) = &self.whole_branch {
            o.insert("wholeBranch".into(), json!({ "passes": true, "heldBy": held.iter().map(|h| json!({ "commit": h.commit, "subject": h.subject, "why": h.why })).collect::<Vec<_>>() }));
        }
        if let Some(a) = &self.already {
            o.insert("alreadyLanded".into(), json!({ "by": a.by, "at": a.at, "commit": a.commit }));
        }
        Value::Object(o)
    }
}

/// How to land (src/gate.ts LandOptions).
#[derive(Debug, Clone, Default)]
pub struct LandOptions {
    pub target: String,
    /// Skip validation (checks still run).
    pub force: bool,
    /// Validate, build the candidate and run checks, but don't advance the target.
    pub dry_run: bool,
    /// Acceptance commands for this transaction: must pass now; kept for later landings with landing.accumulate.
    pub accept: Vec<String>,
    pub max_attempts: i64,
    /// Never defer: reject dirty reads, and ignore reservations.
    pub no_defer: bool,
    /// A background readiness probe: a dry run that leaves no trace in the gate's history (no commit_rec row, no
    /// reservations). The agent is still notified.
    pub probe: bool,
    /// With probe: build the candidate but run no checks.
    pub skip_checks: bool,
    /// An automatic landing: a textual conflict with the target rejects it; nothing is resolved for it.
    pub no_conflicts: bool,
    /// Compare-and-swap from this tip only (`mascc serve`'s `commit` with `expect`): the landing validates against it
    /// and moves the target from it only ([`Target::swap`]). If the target's tip is another one, when the landing
    /// starts or at any later point up to the ref update, the landing fails with [`Error::Conflict`] (nothing
    /// recorded, nothing landed) instead of validating again against the new tip; `max_attempts` does not apply.
    pub expect_tip: Option<String>,
    /// Who lands, as the landing's record says (and a later landing of the same work answers, [`AlreadyLanded`]):
    /// None is `mascc land`.
    pub by: Option<String>,
}

/// Who lands when [`LandOptions::by`] does not say.
pub const LANDED_BY_DEFAULT: &str = "mascc land";

/// The answer to a landing of work that landed already (spec/sdk.md "Landing work twice"): `landed`, with who landed
/// it, when and as which commit ([`AlreadyLanded`]), from the record of that landing. None when `txn` did not land.
pub fn already_landed(db: &Db, txn: &TxnRow, target: &str) -> Result<Option<LandResult>> {
    if txn.status != "committed" {
        return Ok(None);
    }
    let detail: Value = db.last_txn_event(txn.id, &["commit"])?.and_then(|e| e.detail_json).and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
    let s = |k: &str| detail.get(k).and_then(Value::as_str).map(str::to_string);
    let mut r = LandResult::new(txn, &s("target").unwrap_or_else(|| target.to_string()), 1);
    r.result = "landed";
    r.attempts = 0;
    r.candidate = s("landed");
    r.already = Some(AlreadyLanded { by: s("via").unwrap_or_else(|| LANDED_BY_DEFAULT.into()), at: txn.ended_at, commit: s("landed") });
    Ok(Some(r))
}

// ---------------------------------------------------------------- small helpers

/// The first sentence of `text` (its first line, up to a ". " outside backticks), without its final period.
pub fn first_sentence(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let mut ticks = false;
    let chars: Vec<char> = line.chars().collect();
    let mut end = chars.len();
    for i in 0..chars.len() {
        match chars[i] {
            '`' => ticks = !ticks,
            '.' if !ticks && chars.get(i + 1) == Some(&' ') && chars.get(i + 2).is_some_and(|c| c.is_uppercase()) => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let s: String = chars[..end].iter().collect();
    s.trim_end_matches('.').trim_end().to_string()
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {}", if n == 1 { word.to_string() } else { format!("{word}s") })
}

fn uniq<T: Clone + PartialEq>(v: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out: Vec<T> = vec![];
    for x in v {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

/// Run `f` in one store transaction, with the analysis error kept.
pub fn in_tx<T>(db: &Db, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
    let mut err: Option<Error> = None;
    let out = db.with_tx(|db| match f(db) {
        Ok(v) => Ok(v),
        Err(e) => {
            let m = e.to_string();
            err = Some(e);
            Err(mascc_stig_store::StoreError::Other(m))
        }
    });
    match (out, err) {
        (_, Some(e)) => Err(e),
        (Ok(v), None) => Ok(v),
        (Err(e), None) => Err(e.into()),
    }
}

/// Run git with mascc's identity when the user has none git commits with (candidate merge commits need one).
fn git_id(cwd: &str, args: &[&str]) -> std::result::Result<String, GitError> {
    let mut all = mascc_stig_git::git::commit_identity(cwd).to_vec();
    all.extend_from_slice(args);
    git(cwd, &all)
}

/// The last `n` UTF-16 units of `s`, as `s.slice(-n)`.
fn tail16(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    if u.len() <= n {
        return s.to_string();
    }
    String::from_utf16_lossy(&u[u.len() - n..])
}

/// Run a landing check: `/bin/sh -c <command>` in `cwd` with MASCC_CANDIDATE=1, killed (with its process group) after
/// `timeout_ms`.
pub fn run_command(command: &str, cwd: &str, timeout_ms: i64, source: &'static str) -> CheckRun {
    use std::os::unix::process::CommandExt;
    let t0 = Instant::now();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", command])
        .current_dir(cwd)
        .env("MASCC_CANDIDATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // A check may run for minutes: it must not hold another thread's pipe open meanwhile.
    let spawned = mascc_stig_git::child::stdio_only(&mut cmd).spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            return CheckRun { command: command.into(), source, ok: false, code: None, ms: t0.elapsed().as_millis() as i64, timed_out: false, output: e.to_string() };
        }
    };
    // Drain both pipes while supervising the group. A descendant can inherit a pipe
    // and outlive the shell, so neither reads nor reader joins may block reaping.
    use std::os::fd::AsRawFd;
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let group = -(child.id() as i32);
    for fd in [out_pipe.as_raw_fd(), err_pipe.as_raw_fd()] {
        // SAFETY: both descriptors are live, owned pipe read ends.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            let error = std::io::Error::last_os_error();
            unsafe { libc::kill(group, libc::SIGKILL) };
            let _ = child.wait();
            return CheckRun { command: command.into(), source, ok: false, code: None, ms: t0.elapsed().as_millis() as i64, timed_out: false, output: error.to_string() };
        }
    }
    fn drain(pipe: &mut impl Read, tail: &mut Vec<u8>) -> bool {
        // Enough bytes for the last 2000 UTF-16 units, even across a split character.
        const KEEP: usize = 8192;
        let mut buf = [0; KEEP];
        let mut active = false;
        for _ in 0..32 {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    active = true;
                    tail.extend_from_slice(&buf[..n]);
                    tail.drain(..tail.len().saturating_sub(KEEP));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        active
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let deadline = Duration::from_millis(timeout_ms.max(0) as u64);
    let mut terminate_at = None;
    let status = loop {
        let active = drain(&mut out_pipe, &mut stdout) | drain(&mut err_pipe, &mut stderr);
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if timeout_ms > 0 && t0.elapsed() >= deadline {
            if let Some(until) = terminate_at {
                if Instant::now() >= until {
                    unsafe { libc::kill(group, libc::SIGKILL) };
                    break child.wait().ok();
                }
            } else {
                unsafe { libc::kill(group, libc::SIGTERM) };
                terminate_at = Some(Instant::now() + Duration::from_millis(250));
            }
        }
        if !active {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let timed_out = terminate_at.is_some();
    if timed_out {
        unsafe { libc::kill(group, libc::SIGKILL) };
    }
    drain(&mut out_pipe, &mut stdout);
    drain(&mut err_pipe, &mut stderr);
    let mut out = String::from_utf8_lossy(&stdout).into_owned();
    out.push_str(&String::from_utf8_lossy(&stderr));
    let ok = !timed_out && status.is_some_and(|s| s.success());
    let code = if ok { Some(0) } else { status.and_then(|s| s.code()).filter(|_| !timed_out) };
    let clipped = if out.encode_utf16().count() > 2000 { format!("…{}", tail16(&out, 2000)) } else { out };
    let prefix = if timed_out { format!("[timed out after {}s]\n", ((timeout_ms as f64) / 1000.0 + 0.5).floor() as i64) } else { String::new() };
    CheckRun { command: command.into(), source, ok, code, ms: t0.elapsed().as_millis() as i64, timed_out, output: format!("{prefix}{clipped}") }
}

/// Why a check run failed, for the result reason: "check failed: npm test (exit 1)", "check timed out after 20m: npm test".
pub fn check_failure(run: &CheckRun, timeout_ms: i64) -> String {
    let what = if run.source == "setup" { "setup" } else { "check" };
    if run.timed_out {
        return format!("{what} timed out after {}: {}", format_duration(timeout_ms), run.command);
    }
    format!("{what} failed: {}{}", run.command, run.code.map(|c| format!(" (exit {c})")).unwrap_or_default())
}

/// The accumulated acceptance checks: (command, added_by_txn).
pub fn accumulated_checks(db: &Db) -> Result<Vec<(String, Option<i64>)>> {
    Ok(stored_checks(db)?)
}

/// `accumulated` of `mascc land --json`.
pub fn accumulated_json(db: &Db) -> Result<Value> {
    Ok(Value::Array(accumulated_checks(db)?.into_iter().map(|(c, t)| json!({ "command": c, "added_by_txn": t })).collect()))
}

/// The base a transaction's workspace started from: the workspace record's, else the HEAD mascc first saw.
pub fn workspace_base(db: &Db, txn: &TxnRow) -> Result<Option<String>> {
    Ok(db.get_workspace(&txn.workspace.id)?.and_then(|w| w.base_commit).or_else(|| txn.base_commit.clone()))
}

/// Put a detached-HEAD workspace's work on a branch, so it can land and later commits stay on it
/// (src/workspace.ts adoptDetached). Git first, then the store (the caller's transaction is not held over git).
pub fn adopt_detached(db: &Db, txn: &TxnRow, policy: &Policy, target: &str, now: i64) -> Result<String> {
    let base_name = txn.task_key.clone().unwrap_or_else(|| format!("txn-{}", txn.id));
    let prefix = policy.workspaces.branch_prefix.clone();
    if txn.workspace.kind != GIT_WORKTREE {
        return Err(Error::Msg(format!("a workspace of kind {} can't be put on a branch", txn.workspace.kind)));
    }
    let (branch, head) = mascc_stig_git::git_worktree::create::branch_detached(txn.locator(), &prefix, &base_name).map_err(|e| Error::Msg(e.to_string()))?;
    let name = branch.strip_prefix(&prefix).unwrap_or(&branch).to_string();
    in_tx(db, |db| {
        set_txn_branch(db, txn.id, &branch)?;
        db.insert_txn_event(txn.id, "adopt", now, Some(&json!({ "branch": branch, "head": head })))?;
        let existing = db.get_workspace(&txn.workspace.id)?;
        let w = mascc_stig_core::types::WorkspaceRow {
            workspace: txn.workspace.clone(),
            owner: existing.as_ref().and_then(|e| e.owner.clone()),
            branch: Some(branch.clone()),
            base_commit: existing.as_ref().and_then(|e| e.base_commit.clone()).or_else(|| txn.base_commit.clone()),
            target: existing.as_ref().and_then(|e| e.target.clone()).or_else(|| Some(target.to_string())),
            origin: existing.as_ref().map(|e| e.origin.clone()).unwrap_or_else(|| "adopted".into()),
            name: Some(name.clone()),
            task_key: txn.task_key.clone(),
            created_at: Some(existing.as_ref().and_then(|e| e.created_at).unwrap_or(now)),
            removed_at: None,
        };
        db.record_workspace(&w)?;
        Ok(())
    })?;
    Ok(branch)
}

// ---------------------------------------------------------------- conflicts

/// File content at an index stage of a conflicted merge (1 base, 2 ours = target, 3 theirs = branch), byte-exact.
fn stage_text(dir: &str, stage: u8, file: &str) -> Option<String> {
    let o = Command::new("git").args(["show", &format!(":{stage}:{file}")]).current_dir(dir).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Finish a conflicted candidate merge when every conflicted file only has concurrent additions of new, differently
/// named definitions (landing.ww: symbol): keep both, target's first, and commit the merge. False (merge left
/// conflicted) when any file has another kind of conflict.
fn resolve_concurrent_additions(dir: &str, conflicted: &[String]) -> std::result::Result<bool, GitError> {
    let mut merged: Vec<(String, String)> = vec![];
    for file in conflicted {
        let oid = |stage: u8| git_maybe(dir, &["rev-parse", "-q", "--verify", &format!(":{stage}:{file}")]).filter(|s| !s.is_empty());
        let (Some(b), Some(o), Some(t)) = (oid(1), oid(2), oid(3)) else { return Ok(false) };
        let (Some(base), Some(ours), Some(theirs)) = (stage_text(dir, 1, file), stage_text(dir, 2, file), stage_text(dir, 3, file)) else { return Ok(false) };
        let oh = mascc_stig_git::git::blob_hunks(dir, &b, &o);
        let th = mascc_stig_git::git::blob_hunks(dir, &b, &t);
        let text = match (oh, th) {
            (Some(oh), Some(th)) => merge_concurrent_additions(file, &base, &ours, &theirs, &oh, &th),
            _ => None,
        };
        let Some(text) = text else { return Ok(false) };
        merged.push((file.clone(), text));
    }
    for (file, text) in &merged {
        std::fs::write(Path::new(dir).join(file), text).map_err(|e| GitError { message: e.to_string(), args: vec![], code: None })?;
        git(dir, &["add", "--", file])?;
    }
    git_id(dir, &["commit", "-q", "--no-edit"])?;
    Ok(true)
}

// ---------------------------------------------------------------- the landing

/// The `txn_event` a landing records when it starts (spec/grpc.md "Events": `landing`).
pub const LANDING_EVENT: &str = "landing";
/// The `txn_event` a landing records with its outcome, whatever it is (spec/grpc.md "Events": `landed`, `rejected`,
/// `deferred`): the result, the summary sentence, the files, the checks and the blocking findings.
pub const OUTCOME_EVENT: &str = "outcome";

/// The detail of the [`OUTCOME_EVENT`]: what a harness shows a person, without the checks' output.
fn outcome_detail(r: &LandResult, files: &[String]) -> Value {
    let findings: Vec<Value> = r
        .blocking
        .iter()
        .map(|f| json!({ "kind": f.kind, "severity": f.severity.as_str(), "path": f.path, "message": first_sentence(&f.message) }))
        .collect();
    let checks: Vec<Value> = r.checks.iter().map(|c| json!({ "command": c.command, "source": c.source, "ok": c.ok, "ms": c.ms })).collect();
    json!({
        "result": r.result, "target": r.target, "candidate": r.candidate, "targetTip": r.target_tip, "summary": r.summary(),
        "reason": r.reason, "files": files, "checks": checks, "findings": findings, "held": r.held.len(),
    })
}

fn record(db: &Db, opts: &LandOptions, r: &LandResult, base: Option<&str>, started_at: i64, cause: LandCause, files: &[String]) -> Result<()> {
    if opts.probe {
        return Ok(());
    }
    if !opts.dry_run {
        db.insert_txn_event(r.txn_id, OUTCOME_EVENT, now_ms(), Some(&outcome_detail(r, files)))?;
    }
    let checks: Vec<Value> = r.checks.iter().map(|c| c.to_json(false)).collect();
    insert_commit_rec(
        db,
        &CommitRec {
            txn_id: r.txn_id,
            target: &r.target,
            base,
            target_tip: r.target_tip.as_deref(),
            candidate: r.candidate.as_deref(),
            result: r.result,
            reason: r.reason.as_deref(),
            attempts: r.attempts,
            checks_json: mascc_stig_core::json::stringify(&Value::Array(checks)),
            started_at,
            finished_at: now_ms(),
            cause,
            waits_for_json: (r.result == "deferred").then(|| mascc_stig_core::json::stringify(&json!(r.waits_for))),
        },
    )?;
    Ok(())
}

/// Land `txn`: validate, build the candidate, check it, and move the target ref with a compare-and-swap from the tip
/// that was validated. If the target moved between the validation and the ref update, the whole landing runs again
/// against the new tip. At most `max_attempts` attempts; then the landing is rejected ("kept moving").
pub fn land(db: &Db, ctx: &RepoContext, txn: &TxnRow, policy: &Policy, opts: &LandOptions) -> Result<LandResult> {
    land_with(db, ctx, txn, policy, opts, workspaces::target(ctx, Some(&txn.workspace), &opts.target).as_ref())
}

/// [`land`] into `target`, whose name is `opts.target`: its tip is read and it is moved through it only.
pub fn land_with(db: &Db, ctx: &RepoContext, txn: &TxnRow, policy: &Policy, opts: &LandOptions, target: &dyn Target) -> Result<LandResult> {
    debug_assert_eq!(target.name(), opts.target);
    let r = crate::gitcache::scope(|| parse_scope(|| land_scoped(db, ctx, txn, policy, opts, target)));
    if !opts.probe && !opts.dry_run && r.as_ref().is_ok_and(|r| r.already.is_none()) {
        // Work state: a landing changes where every open work stands (its `state` event).
        let moved = r.as_ref().is_ok_and(|r| matches!(r.result, "landed" | "partial"));
        crate::state::queue(ctx, crate::state::Job::Landed(txn.id, moved));
    }
    r
}

fn land_scoped(db: &Db, ctx: &RepoContext, txn_in: &TxnRow, policy: &Policy, opts: &LandOptions, target_ref: &dyn Target) -> Result<LandResult> {
    let started_at = now_ms();
    // A work of another host under `sync.content: metadata`: its text never left its host, so no landing check here
    // can judge it; its host lands it (spec/distributed.md §7).
    if !mascc_stig_store::log::is_own_txn(db, txn_in.id)? && mascc_stig_store::log::work_content(db, txn_in.id)? == mascc_stig_core::policy::CONTENT_METADATA {
        return Err(Error::Msg(format!(
            "work {} is host {}'s, under sync.content: metadata: its code is not on this machine, so it can't be checked or landed here; its host lands it",
            txn_in.global_id(),
            txn_in.host.as_deref().unwrap_or("?")
        )));
    }
    // An attached workspace's work is landed by its host, which records it (`land --record`): never by mascc.
    if txn_in.workspace.kind == mascc_stig_core::workspace::ATTACHED && txn_in.status == "open" {
        return Err(Error::Msg(crate::attached::land_refusal(txn_in, None)));
    }
    // Work that landed already: that landing is the answer (another caller's, or mascc's own), not a rejection.
    if let Some(r) = already_landed(db, txn_in, &opts.target)? {
        return Ok(r);
    }
    // Work lands at the isolation level it began under (a policy changed while it ran: crate::policy_watch).
    let policy = &*crate::policy_watch::for_work(db, txn_in, policy)?;
    if !opts.probe && !opts.dry_run {
        // For the event stream: a landing began (its outcome follows). Not a reason to fail the landing.
        let _ = db.insert_txn_event(txn_in.id, LANDING_EVENT, started_at, Some(&json!({ "target": opts.target, "auto": opts.no_conflicts, "by": opts.by.as_deref().unwrap_or(LANDED_BY_DEFAULT) })));
        // Its state: landing, in progress (recorded off the landing's path).
        crate::state::queue(ctx, crate::state::Job::Started(txn_in.id));
    }
    let mut validated_at: Vec<String> = vec![];
    let prepared = prepared_state(db, txn_in.id)?;
    let mut txn = txn_in.clone();
    let mut attempt = 1;
    loop {
        if let Some(mut r) = land_once(db, ctx, target_ref, &txn, policy, opts, attempt, &mut validated_at, started_at)? {
            r.validated_at = validated_at.clone();
            if let Some(p) = prepared.filter(|p| p.target == opts.target) {
                let moved = p.base.as_deref() != validated_at.first().map(String::as_str);
                r.prepared = Some(PreparedInfo { base: p.base, moved });
            }
            return Ok(r);
        }
        txn = db.get_txn(txn.id)?.unwrap_or(txn); // a detached HEAD may have been given a branch
        attempt += 1;
    }
}

/// The target is not at the tip a landing with `expect_tip` must swap from: the conflict, with the tip it has now.
fn conflict(target: &dyn Target) -> Error {
    Error::Conflict { target: target.name().to_string(), tip: target.tip() }
}

/// The key of a finding, for telling the dependency findings among the blocking ones.
fn same_finding(a: &Finding, b: &Finding) -> bool {
    a.kind == b.kind && a.path == b.path && a.lines == b.lines && a.message == b.message && a.symbols == b.symbols && a.other == b.other
}

/// How the agent saw the code its peek findings depend on (their symbols' tags).
fn sources_of(fs: &[&Finding]) -> Vec<PeekSource> {
    fs.iter().flat_map(|f| f.symbols.iter().flatten().filter_map(|s| tag_source(s))).collect()
}

/// "which you read", "which mascc showed you in a warning", or both.
fn seen_which(fs: &[&Finding]) -> &'static str {
    let s = sources_of(fs);
    let (read, warn) = (s.contains(&PeekSource::Read), s.contains(&PeekSource::Warning));
    if read && warn {
        "which you read and a warning showed you"
    } else if warn {
        "which mascc showed you in a warning"
    } else {
        "which you read"
    }
}

/// The state of one attempt, with the outcomes that end it.
struct Attempt<'a> {
    db: &'a Db,
    target: &'a dyn Target,
    policy: &'a Policy,
    opts: &'a LandOptions,
    txn: TxnRow,
    res: LandResult,
    started_at: i64,
    attempt: i64,
    /// Paths this landing would write: what a starvation reservation covers (with the blocking findings' paths).
    write_set: Vec<String>,
    deadlocked: bool,
}

impl Attempt<'_> {
    fn reserve_if_starving(&mut self, db: &Db, cause: LandCause) -> Result<()> {
        if self.opts.probe {
            return Ok(());
        }
        if let Some(reserved) = reserve_if_starving(db, self.policy, &self.txn, &self.write_set, &self.res.blocking, cause, now_ms())? {
            self.res.reserved = reserved;
        }
        Ok(())
    }

    fn reject(&mut self, reason: String, cause: LandCause) -> Result<Option<LandResult>> {
        self.res.result = "rejected";
        self.res.reason = Some(reason);
        let db = self.db;
        in_tx(db, |db| {
            record(db, self.opts, &self.res, None, self.started_at, cause, &self.write_set)?;
            self.reserve_if_starving(db, cause)
        })?;
        Ok(Some(self.res.clone()))
    }

    /// Defer instead of rejecting or proceeding: waiting for `waits_for`. None when deferring isn't allowed: --no-defer,
    /// the streak has outlasted max_wait, or it would close a cycle in the wait-for graph.
    fn defer(&mut self, waits_for: Vec<i64>, reason: String) -> Result<Option<LandResult>> {
        if self.opts.no_defer {
            return Ok(None);
        }
        if let Some(since) = deferral_streak_start(self.db, self.txn.id)? {
            if now_ms() - since > self.policy.landing.contention.max_wait_ms {
                return Ok(None);
            }
        }
        if would_deadlock(self.db, self.txn.id, &waits_for)? {
            self.deadlocked = true;
            return Ok(None);
        }
        self.res.result = "deferred";
        self.res.reason = Some(reason);
        self.res.waits_for = waits_for;
        in_tx(self.db, |db| record(db, self.opts, &self.res, None, self.started_at, "deferred", &self.write_set))?;
        Ok(Some(self.res.clone()))
    }

    /// The target moved after this attempt's validation: validate again (the next attempt), unless attempts ran out.
    /// With `expect_tip`: a conflict, never another attempt.
    fn moved(&mut self) -> Result<Option<LandResult>> {
        if self.opts.expect_tip.is_some() {
            return Err(conflict(self.target));
        }
        if self.attempt < self.opts.max_attempts {
            return Ok(None);
        }
        self.res.attempts = self.attempt;
        let t = self.opts.target.clone();
        self.reject(format!("{t} kept moving: gave up after {} attempts", self.attempt), "moved")
    }

    fn notify(&mut self, report: &TxnReport, findings: &[Finding]) -> Result<()> {
        let mut r = report.clone();
        r.findings = findings.to_vec();
        self.res.notified = in_tx(self.db, |db| {
            Ok(enqueue_finding_notifications(db, &r, &NotifyOpts { min_severity: Severity::Low, now: now_ms(), repo_cwd: None, refresh_mode: None, relevance_lines: None })?.queued)
        })?;
        Ok(())
    }
}

fn held_of(sel: &[(crate::checkpoints::Checkpoint, String)]) -> Vec<Held> {
    sel.iter().map(|(c, why)| Held { commit: c.commit.clone(), subject: c.subject.clone(), why: why.clone() }).collect()
}

/// One attempt. Ok(None): the target moved after the validation; validate again.
#[allow(clippy::too_many_arguments)]
fn land_once(
    db: &Db, ctx: &RepoContext, target_ref: &dyn Target, txn_in: &TxnRow, policy: &Policy, opts_in: &LandOptions, attempt: i64, validated_at: &mut Vec<String>, started_at: i64,
) -> Result<Option<LandResult>> {
    let probe_opts;
    let opts = if opts_in.probe {
        probe_opts = LandOptions { dry_run: true, ..opts_in.clone() };
        &probe_opts
    } else {
        opts_in
    };
    let cwd = ctx.cwd();
    let cwd = cwd.as_str();
    let target = opts.target.as_str();
    let mut a = Attempt {
        db,
        target: target_ref,
        policy,
        opts,
        txn: txn_in.clone(),
        res: LandResult::new(txn_in, target, attempt),
        started_at,
        attempt,
        write_set: vec![],
        deadlocked: false,
    };
    a.res.uncaptured = workspaces::uncaptured(db, txn_in.id);
    // Another landing of this work (another caller's, or mascc's own automatic one) ended while this one validated: its
    // landing is the answer, before a compare-and-swap would call the target's move (that landing's) a conflict.
    if let Some(r) = db.get_txn(txn_in.id)?.and_then(|t| (t.status == "committed").then_some(t)) {
        return already_landed(db, &r, target);
    }
    // A compare-and-swap from an expected tip: nothing happens if the target is elsewhere already.
    if opts.expect_tip.is_some() && target_ref.tip() != opts.expect_tip {
        return Err(conflict(target_ref));
    }
    // ---- preconditions ----
    if a.txn.status != "open" {
        let s = match a.txn.status.as_str() {
            "committed" => "done".to_string(),
            "aborted" => "dropped".to_string(),
            s => s.to_string(),
        };
        return a.reject(format!("this work is {s}"), "precondition");
    }
    if a.txn.branch.as_deref() == Some(target) {
        return a.reject(format!("this work is on the target branch {target} itself"), "precondition");
    }
    // A git worktree no longer linked to the repository (its git dir gone, another repository's, its branch gone, or
    // no history shared with the target) is said so, before any git step fails on it.
    if let Some(b) = workspaces::broken(ctx, &a.txn.workspace, Some(target)) {
        a.res.workspace_broken = Some(b.why);
        return a.reject(b.sentence, "precondition");
    }
    if !workspaces::exists(&a.txn.workspace) {
        return a.reject("workspace no longer exists".into(), "precondition");
    }
    match workspaces::status(&a.txn.workspace) {
        Some(d) if d.is_empty() => {}
        _ => return a.reject("uncommitted changes in the workspace: commit them first (the landing check lands commits)".into(), "precondition"),
    }
    if a.txn.branch.is_none() {
        // A detached HEAD (Codex's workspaces, by default): adopt it onto a branch so it can land and later commits stay on it.
        let head = workspaces::head(&a.txn.workspace);
        let nothing = match &head {
            None => true,
            Some(h) => {
                let from = target_ref.tip().unwrap_or_else(|| h.clone());
                commits_between(cwd, &from, h).is_empty()
            }
        };
        if nothing {
            return a.reject("workspace is on a detached HEAD with nothing to integrate".into(), "precondition");
        }
        if opts.dry_run {
            return a.reject("workspace is on a detached HEAD: a real landing would first put it on a branch".into(), "precondition");
        }
        match adopt_detached(db, &a.txn, policy, target, now_ms()) {
            Ok(branch) => {
                a.txn = db.get_txn(a.txn.id)?.expect("the transaction exists");
                a.res.branch = Some(branch.clone());
                a.res.adopted = Some(branch);
            }
            Err(e) => return a.reject(format!("workspace is on a detached HEAD and could not be put on a branch: {e}"), "precondition"),
        }
    }
    let txn = a.txn.clone();
    let branch = txn.branch.clone().unwrap_or_default();
    if branch == target {
        return a.reject(format!("this work is on the target branch {target} itself"), "precondition");
    }
    let Some(branch_tip) = rev_parse(cwd, &format!("refs/heads/{branch}")) else {
        return a.reject(format!("branch {branch} not found"), "precondition");
    };
    let Some(target_now) = target_ref.tip() else {
        return a.reject(format!("target branch {target} not found"), "precondition");
    };
    // The tip this attempt validates against and swaps from: with `expect_tip`, that one only.
    if opts.expect_tip.as_ref().is_some_and(|t| *t != target_now) {
        return Err(conflict(target_ref));
    }
    let mb = merge_base(cwd, &target_now, &branch_tip);
    // Never a candidate with no merge base: work with no history in common with the target would bring a whole
    // unrelated history into it.
    if mb.is_none() && mascc_stig_git::git::has_object(cwd, &format!("{branch_tip}^{{commit}}")) && mascc_stig_git::git::has_object(cwd, &format!("{target_now}^{{commit}}")) {
        let b = mascc_stig_git::git_worktree::link::LinkBreak::NoCommonHistory { branch: Some(branch.clone()), target: target.to_string() };
        a.res.workspace_broken = Some(b.why());
        return a.reject(b.sentence(&a.txn.workspace.locator, &mascc_stig_git::git_worktree::link::repo_name(&ctx.repo.common_dir)), "precondition");
    }
    a.write_set = mb.as_deref().map(|mb| changed_files(cwd, mb, &branch_tip)).unwrap_or_default();
    // A workspace created from history the target doesn't have would bring that history along.
    if policy.workspaces.foreign_base == "reject" && !opts.force {
        if let Some(foreign) = foreign_base(cwd, workspace_base(db, &txn)?.as_deref(), target, Some(&branch)) {
            let n = foreign.commits.len();
            let from = foreign.from.clone().unwrap_or_else(|| foreign.base.chars().take(10).collect());
            let base10: String = foreign.base.chars().take(10).collect();
            a.res.foreign_base = Some(foreign);
            return a.reject(
                format!(
                    "the workspace was created from {from}, not {target}: landing would also bring {} commit{} {target} doesn't have (rebase onto it: git rebase --onto {target} {base10}; or set workspaces.foreign_base to \"allow\")",
                    if n == 50 { "50+".to_string() } else { n.to_string() },
                    if n == 1 { "" } else { "s" }
                ),
                "precondition",
            );
        }
    }

    // ---- 1. validation ----
    let v = validate_work(db, ctx, &txn, policy, target, &WorkOpts { mb: mb.as_deref(), branch_tip: &branch_tip, target_now: &target_now, force: opts.force, live: false })?;
    let mut report = v.report;
    let peeks = v.peeks;
    // The validation read the target itself: it must have seen the tip this attempt builds on.
    if report.snapshot.target_tip.as_deref().is_some_and(|t| t != target_now) {
        return a.moved();
    }
    validated_at.push(target_now.clone());
    let (blocking, below) = blocking_findings(&mut report, policy);
    a.res.below_threshold = below;
    a.res.warnings = report.findings.iter().filter(|f| !blocking.iter().any(|b| b == *f)).cloned().collect();
    let mut selection: Option<Selection> = None;
    let mut selection_cause: LandCause = "findings";
    let select = |db: &Db, blockers: &[Finding], conflicted: &[String]| -> Result<Option<Selection>> {
        let Some(mb) = mb.as_deref() else { return Ok(None) };
        if policy.landing.scope == "whole" || opts.force {
            return Ok(None);
        }
        let attr = attribute(db, &txn, cwd, mb, &branch_tip)?;
        // maximal: only what the findings implicate; the candidate is then built one unit at a time.
        if policy.landing.scope == "maximal" {
            return Ok(select_checkpoints(cwd, &attr, blockers, &[], false));
        }
        Ok(select_checkpoints(cwd, &attr, blockers, conflicted, true))
    };
    if !blocking.is_empty() && !opts.force {
        a.res.blocking = blocking.clone();
        // Stall instead of abort: the only blockers are dirty reads of transactions that may still land (open), or just did.
        let now = now_ms();
        let mut waits: Vec<Option<DirtyReadWait>> = vec![];
        for f in &blocking {
            let sender = f.other.as_ref().and_then(|o| o.txn_id);
            waits.push(match (f.kind == "dirty_read" || f.kind == "read_version_mismatch", sender) {
                (true, Some(s)) => dirty_read_wait(db, policy, s, now)?,
                _ => None,
            });
        }
        let stallable = policy.rules.get("dirty_read").and_then(|r| r.options.contention) == Some("stall") && waits.iter().all(Option::is_some);
        let is_peek = |f: &Finding| peeks.iter().any(|p| same_finding(p, f));
        let peeked: Vec<&Finding> = blocking.iter().filter(|f| is_peek(f)).collect();
        if stallable {
            let names = uniq(blocking.iter().flat_map(|f| f.symbols.iter().flatten().cloned())).join(", ");
            let ids = uniq(waits.iter().filter_map(|w| w.as_ref().unwrap().wait_for));
            let labels = uniq(waits.iter().map(|w| w.as_ref().unwrap().label.clone()));
            let wait_of = |f: &Finding| -> Option<i64> { blocking.iter().position(|b| std::ptr::eq(b, f) || same_finding(b, f)).and_then(|i| waits[i].as_ref().unwrap().wait_for) };
            // Other works it waits for (a resting dirty read of the same peer is the same wait).
            let peers: HashSet<Option<i64>> = peeked.iter().map(|f| wait_of(f)).collect();
            let others = uniq(waits.iter().map(|w| w.as_ref().unwrap()).filter(|w| !peers.contains(&w.wait_for)).map(|w| w.label.clone()));
            let reason = if !peeked.is_empty() {
                let peeked_owned: Vec<Finding> = peeked.iter().map(|f| (*f).clone()).collect();
                format!(
                    "waiting for {}: your code uses their version, {} (dirty read){}",
                    wait_text(db, &peeked_owned, &wait_of)?,
                    seen_which(&peeked),
                    if others.is_empty() { String::new() } else { format!("; and for {} to land", others.join(", ")) }
                )
            } else {
                format!("waiting for {} to land: your change uses {} uncommitted change (dirty read)", labels.join(", "), if names.is_empty() { "its".to_string() } else { names })
            };
            if let Some(d) = a.defer(ids, reason)? {
                return Ok(Some(d));
            }
        }
        // Each would wait for the other: reject this one rather than wait forever, and say how to break the cycle.
        let cycle = if a.deadlocked && !peeked.is_empty() {
            let peeked_owned: Vec<Finding> = peeked.iter().map(|f| (*f).clone()).collect();
            let names = uniq(peeked.iter().flat_map(|f| f.symbols.iter().flatten().map(|s| untag(s).to_string()))).join(", ");
            Some(format!(
                "a dependency cycle: your code uses {} ({}), and that work is already waiting for yours to land. Change your code to work with {target}'s {names}, then land again",
                wait_text(db, &peeked_owned, &|_| None)?,
                seen_how(sources_of(&peeked))
            ))
        } else {
            None
        };
        // Tell the transaction's agent why, through the normal notification path.
        a.notify(&report, &blocking)?;
        if let Some(cycle) = cycle {
            return a.reject(cycle, "findings");
        }
        selection = select(db, &blocking, &[])?;
        // The calls it breaks are what the agent must fix: say them in the reason too.
        let broken: Vec<&Finding> = blocking.iter().filter(|f| f.kind == "write_skew" && f.direction.as_deref() == Some("outgoing")).collect();
        let why = if broken.is_empty() {
            String::new()
        } else {
            let what = broken_what(&broken);
            format!(": your change breaks {what} on {target}: {}", broken.iter().take(2).map(|f| f.message.as_str()).collect::<Vec<_>>().join("; "))
        };
        if selection.is_none() {
            let n = blocking.len();
            return a.reject(format!("{n} blocking finding{} (rules at \"error\"){why}", if n == 1 { "" } else { "s" }), "findings");
        }
    }

    // ---- 1b. priority: another task's reservation on files this landing writes ----
    if !opts.force && selection.is_none() {
        let now = now_ms();
        let all = in_tx(db, |db| active_reservations(db, policy, now))?;
        let me = task_key_of(&txn);
        let mine = all.iter().find(|r| r.task_key == me);
        let touching: Vec<_> = all
            .iter()
            .filter(|r| r.task_key != me && mine.is_none_or(|m| r.created_at < m.created_at) && r.paths.iter().any(|p| a.write_set.contains(p)))
            .collect();
        if !touching.is_empty() {
            let holders: Vec<i64> = touching.iter().filter_map(|r| r.holder.as_ref().map(|h| h.id)).collect();
            let files = uniq(touching.iter().flat_map(|r| r.paths.iter().filter(|p| a.write_set.contains(p)).cloned()));
            let who = touching
                .iter()
                .map(|r| {
                    format!(
                        "{}{}, after {}",
                        r.holder.as_ref().map(|h| format!("txn #{}", h.id)).unwrap_or_else(|| "a task being redone".into()),
                        if r.task_key.starts_with("txn:") { String::new() } else { format!(" (task {})", r.task_key) },
                        plural(r.rejections as usize, "rejection")
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            let reason = format!("waiting: {} {} reserved for {who}", files.join(", "), if files.len() == 1 { "is" } else { "are" });
            if let Some(d) = a.defer(holders, reason)? {
                return Ok(Some(d));
            }
        }
    }

    // ---- 2 + 3. candidate, checks, compare-and-swap ----
    let mut check_list: Vec<(String, &'static str)> = vec![];
    for cmd in &policy.landing.setup {
        check_list.push((cmd.clone(), "setup"));
    }
    for cmd in &policy.landing.checks {
        check_list.push((cmd.clone(), "policy"));
    }
    for (cmd, _) in accumulated_checks(db)? {
        check_list.push((cmd, "accumulated"));
    }
    for cmd in &opts.accept {
        check_list.push((cmd.clone(), "accept"));
    }
    let mut seen_cmds: HashSet<String> = HashSet::new();
    check_list.retain(|(c, _)| seen_cmds.insert(c.clone()));

    let candidates_dir = ctx.data_dir.join("candidates");
    std::fs::create_dir_all(&candidates_dir).map_err(|e| Error::Msg(e.to_string()))?;
    // landing.scope: maximal: held from the start by the findings, and by inferred groups after check failures.
    let maximal = policy.landing.scope == "maximal" && !opts.force && mb.is_some();
    let finding_held: HashMap<usize, String> = selection.as_ref().map(|s| s.held.iter().map(|(c, why)| (c.index, why.clone())).collect()).unwrap_or_default();
    let mut group_held: HashMap<usize, String> = HashMap::new();
    let units_cell: std::cell::OnceCell<Vec<Unit>> = std::cell::OnceCell::new();
    let units_now = || -> Result<&Vec<Unit>> {
        if units_cell.get().is_none() {
            let attr = attribute(db, &txn, cwd, mb.as_deref().unwrap_or_default(), &branch_tip)?;
            let _ = units_cell.set(units_of(cwd, &attr.checkpoints));
        }
        Ok(units_cell.get().unwrap())
    };

    a.res.attempts = attempt;
    let target_tip = target_ref.tip().unwrap_or_default();
    if target_tip != target_now {
        return a.moved();
    }
    a.res.target_tip = Some(target_tip.clone());
    if commits_between(cwd, &target_tip, &branch_tip).is_empty() {
        // The task's work is already on the target: it's done, so it no longer needs priority.
        in_tx(db, |db| release_reservations(db, &task_key_of(&txn), now_ms(), "nothing to land").map(|_| ()))?;
        return a.reject(format!("nothing to land: {target} already contains {branch}"), "precondition");
    }
    if maximal {
        selection = None; // rebuilt on this attempt's target (what's held is in finding_held / group_held)
    }
    let dir_path = candidates_dir.join(format!("txn{}-{}-{}", txn.id, mascc_stig_core::clock::wall_ms(), a.res.attempts));
    let dir = dir_path.to_string_lossy().into_owned();
    mascc_stig_git::candidate::checkout(&ctx.data_dir, cwd, &dir, &target_tip).map_err(|e| match e {
        mascc_stig_git::candidate::CandidateError::Git(g) => Error::Git(g),
        e => Error::Msg(e.to_string()),
    })?;
    let out = (|| -> Result<Option<LandResult>> {
        let pick = |args: &[String]| -> std::result::Result<(), String> {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            git_id(&dir, &a).map(|_| ()).map_err(|e| e.message)
        };
        // maximal: build the largest landable set on the candidate; None when nothing can land.
        let build_max = |res: &mut LandResult, group_held: &HashMap<usize, String>| -> Result<Option<Built>> {
            git_maybe(&dir, &["merge", "--abort"]);
            git_maybe(&dir, &["reset", "-q", "--hard", &target_tip]);
            let mut held = finding_held.clone();
            held.extend(group_held.iter().map(|(k, v)| (*k, v.clone())));
            // What a held checkpoint completes (an earlier removal whose callers it updates) is held with it.
            let cps: Vec<crate::checkpoints::Checkpoint> = units_now()?.iter().flat_map(|u| u.checkpoints.iter().cloned()).collect();
            held.extend(crate::selective::completed_by_held(cwd, &cps, &held));
            let snapshot = merge_base(cwd, &target_tip, &branch_tip).unwrap_or_else(|| target_tip.clone());
            let b = build_landable(db, cwd, &dir, &txn, units_now()?, &held, &pick, &BuildOpts { resting: true, snapshot: &snapshot, target_tip: &target_tip })?;
            if b.kept.is_empty() {
                res.held = held_of(&b.held);
                return Ok(None);
            }
            if !b.held.is_empty() && policy.landing.strategy == "merge" {
                let picks = git(&dir, &["rev-parse", "HEAD"])?;
                git_id(&dir, &["checkout", "-q", "--detach", &target_tip])?;
                let msg = format!("mascc: land {} of {} checkpoints of {branch} (txn #{})", b.kept.len(), b.kept.len() + b.held.len(), txn.id);
                git_id(&dir, &["merge", "-q", "--no-ff", "--no-edit", "-m", &msg, &picks])?;
            }
            Ok(Some(b))
        };
        let as_selection = |b: Built| Selection { kept: b.kept, held: b.held };
        let mut use_max = maximal && (!finding_held.is_empty() || !group_held.is_empty());
        let mut conflict_why: Option<String> = None;
        if selection.is_none() && !use_max {
            let merged = if policy.landing.strategy == "merge" {
                let msg = format!("mascc: land {branch} (txn #{})", txn.id);
                git_id(&dir, &["merge", "-q", "--no-ff", "--no-edit", "-m", &msg, &branch_tip]).map(|_| ())
            } else {
                git_id(&dir, &["checkout", "-q", "--detach", &branch_tip]).and_then(|_| git_id(&dir, &["rebase", "-q", &target_tip])).map(|_| ())
            };
            if let Err(e) = merged {
                let conflicted: Vec<String> =
                    git_maybe(&dir, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default().split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect();
                let abort: &[&str] = if policy.landing.strategy == "merge" { &["merge", "--abort"] } else { &["rebase", "--abort"] };
                if opts.no_conflicts && !conflicted.is_empty() {
                    git_maybe(&dir, abort);
                    return a.reject(
                        format!(
                            "a merge conflict with {target} in {} needs resolving, and mascc never resolves one on its own: merge {target} into the branch (or rebase onto it), resolve the conflict, and commit",
                            conflicted.join(", ")
                        ),
                        "conflict",
                    );
                }
                let resolved = policy.landing.strategy == "merge" && policy.landing.ww == "symbol" && !conflicted.is_empty() && resolve_concurrent_additions(&dir, &conflicted)?;
                if !resolved {
                    git_maybe(&dir, abort);
                }
                if resolved {
                    a.res.resolved = conflicted;
                } else if maximal && !conflicted.is_empty() {
                    use_max = true; // the units that don't apply are found one at a time
                    selection_cause = "conflict";
                    conflict_why = Some(format!("textual conflict with {target} in {}", conflicted.join(", ")));
                } else {
                    let why = if !conflicted.is_empty() {
                        format!("textual conflict with {target} in {}", conflicted.join(", "))
                    } else {
                        format!("could not {}: {}", policy.landing.strategy, e.message)
                    };
                    selection = if conflicted.is_empty() { None } else { select(db, &[], &conflicted)? };
                    if selection.is_none() {
                        return a.reject(why, "conflict");
                    }
                    selection_cause = "conflict";
                    git_maybe(&dir, &["reset", "-q", "--hard", &target_tip]);
                }
            }
        }
        if use_max {
            let b = build_max(&mut a.res, &group_held)?;
            // Nothing applies on its own: say why the branch as a whole can't land (the conflict), as whole landing would.
            let Some(b) = b else {
                let why = conflict_why.clone().unwrap_or_else(|| {
                    format!("no checkpoint of {branch} can land: {}", a.res.held.first().map(|h| h.why.clone()).unwrap_or_else(|| "all are held".into()))
                });
                return a.reject(why, selection_cause);
            };
            selection = if b.held.is_empty() { None } else { Some(as_selection(b)) }; // everything applied and is valid: an ordinary landing
        } else if let Some(sel) = &selection {
            // Cherry-pick the kept checkpoints onto the target, in order; under the merge strategy, wrap them in one merge.
            let msg = format!("mascc: land {} of {} checkpoints of {branch} (txn #{})", sel.kept.len(), sel.kept.len() + sel.held.len(), txn.id);
            let picked = (|| -> std::result::Result<(), GitError> {
                let mut args = vec!["cherry-pick", "-x", "--allow-empty"];
                args.extend(sel.kept.iter().map(|k| k.commit.as_str()));
                git_id(&dir, &args)?;
                if policy.landing.strategy == "merge" {
                    let picks = git(&dir, &["rev-parse", "HEAD"])?;
                    git_id(&dir, &["checkout", "-q", "--detach", &target_tip])?;
                    git_id(&dir, &["merge", "-q", "--no-ff", "--no-edit", "-m", &msg, &picks])?;
                }
                Ok(())
            })();
            if let Err(e) = picked {
                git_maybe(&dir, &["cherry-pick", "--abort"]);
                let why = format!("the kept checkpoints don't apply to {target} on their own: {}", e.message.split('\n').next().unwrap_or(""));
                return a.reject(why, selection_cause);
            }
        }
        let mut candidate = git(&dir, &["rev-parse", "HEAD"])?;
        a.res.candidate = Some(candidate.clone());

        // A partial candidate that fails a check: does the whole branch pass the same checks on this target tip? Then
        // the subset was broken by what was held (it relied on it, or the held ones complete it), not the work: say so,
        // and offer the whole branch, instead of a rejection that reads as if the work were broken. Rebuilds the
        // candidate checkout as the whole branch merged into the target tip; the landing rejects after it.
        // Some(None): the whole branch merged with the target passes; Some(Some(files)): it conflicts with the target in
        // `files` (what held the subset back, usually), and the branch as it is passes; None: it doesn't pass.
        let whole_passes = || -> Result<Option<Option<Vec<String>>>> {
            git_maybe(&dir, &["merge", "--abort"]);
            git_maybe(&dir, &["cherry-pick", "--abort"]);
            git_maybe(&dir, &["reset", "-q", "--hard", &target_tip]);
            let msg = format!("mascc: check {branch} whole (txn #{})", txn.id);
            if git_id(&dir, &["merge", "-q", "--no-ff", "--no-edit", "-m", &msg, &branch_tip]).is_err() {
                let conflicted: Vec<String> =
                    git_maybe(&dir, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default().split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect();
                git_maybe(&dir, &["merge", "--abort"]);
                git_maybe(&dir, &["reset", "-q", "--hard", &target_tip]);
                // The branch as it is: the project's checks (what can be run without the target's changes).
                if git_maybe(&dir, &["checkout", "-q", "--detach", &branch_tip]).is_none() {
                    return Ok(None);
                }
                let ok = check_list.iter().all(|(command, source)| run_command(command, &dir, policy.landing.timeout_ms, source).ok);
                return Ok(ok.then_some(Some(conflicted)));
            }
            let whole = git(&dir, &["rev-parse", "HEAD"])?;
            if policy.landing.reads == "read-set" && rule_on(&policy.rules, "read_version_mismatch", None) {
                if let Some(from) = merge_base(cwd, &target_tip, &branch_tip) {
                    let r = check_resting(db, cwd, &txn, &from, &branch_tip, &target_tip, None, Some(&whole), &RestingOpts { snapshot: Some(Some(from.clone())), ..Default::default() })?;
                    if r.violations.iter().any(|v| level_of(&policy.rules, "read_version_mismatch", v.severity.unwrap_or(Severity::High), None) == "error") {
                        return Ok(None);
                    }
                }
            }
            if direction_on(&policy.rules, "outgoing") {
                let broken = broken_callers(db, cwd, &txn, &target_tip, Some(&whole))?;
                let mut outgoing = breaks_callers_findings(txn.id, &broken, target, &target_tip, Severity::High);
                let refs = broken_references(db, cwd, &txn, &target_tip, Some(&whole))?;
                outgoing.extend(breaks_references_findings(txn.id, &refs, target, &target_tip, Severity::High));
                if apply_rules(&policy.rules, outgoing).iter().any(blocks) {
                    return Ok(None);
                }
            }
            if policy.landing.conflict_markers && !conflict_marker_check(&dir, &target_tip, policy).ok {
                return Ok(None);
            }
            Ok(check_list.iter().all(|(command, source)| run_command(command, &dir, policy.landing.timeout_ms, source).ok).then_some(None))
        };
        // Reject `why`, offering the whole branch when a partial candidate failed where the whole branch passes.
        let reject_or_offer = |a: &mut Attempt, selection: &Option<Selection>, why: String, cause: LandCause| -> Result<Option<LandResult>> {
            if let Some(sel) = selection.as_ref().filter(|_| !opts.force) {
                if let Some(conflicted) = whole_passes()? {
                    let held = held_of(&sel.held);
                    a.res.held = held.clone();
                    a.res.whole_branch = Some(held);
                    let how = match &conflicted {
                        None => format!("merged with {target}"),
                        Some(files) if files.is_empty() => "as the branch has it".to_string(),
                        Some(files) => format!("as the branch has it (merged with {target}, it conflicts in {})", files.join(", ")),
                    };
                    return a.reject(
                        format!(
                            "the {} that could land without the held {} fail{} on {target}: {why}; the whole branch passes it, {how}: land it whole, once what holds back {} is resolved ({})",
                            plural(sel.kept.len(), "checkpoint"),
                            if sel.held.len() == 1 { "one" } else { "ones" },
                            if sel.kept.len() == 1 { "s" } else { "" },
                            sel.held.iter().map(|(c, _)| c.commit.chars().take(7).collect::<String>()).collect::<Vec<_>>().join(", "),
                            sel.held.first().map(|(_, w)| first_sentence(w)).unwrap_or_default()
                        ),
                        cause,
                    );
                }
            }
            a.reject(why, cause)
        };

        // The resting rule, on the candidate: every changed line against the interfaces it rests on, and every interface
        // change against the concurrent uses it would break. A rule at "off" is not computed; at "warn" it doesn't block.
        if policy.landing.reads == "read-set" && !opts.force && policy.landing.validate && rule_on(&policy.rules, "read_version_mismatch", None) {
            let from = merge_base(cwd, &target_tip, &branch_tip);
            let r = match &from {
                Some(from) => Some(check_resting(
                    db,
                    cwd,
                    &txn,
                    from,
                    &branch_tip,
                    &target_tip,
                    None,
                    Some(&candidate),
                    &RestingOpts { snapshot: Some(Some(from.clone())), ..Default::default() },
                )?),
                None => None,
            };
            a.res.read_version = r.as_ref().map(|r| (r.lines_checked, r.uses));
            if let Some(r) = r {
                let violations: Vec<_> = r
                    .violations
                    .into_iter()
                    .filter(|v| level_of(&policy.rules, "read_version_mismatch", v.severity.unwrap_or(Severity::High), None) == "error")
                    .collect();
                if !violations.is_empty() {
                    let found = apply_rules(&policy.rules, violations.iter().map(|v| resting_finding(txn.id, v, target, &target_tip)).collect());
                    a.res.blocking = found.clone();
                    // Stall instead of reject when every violation is a dirty read of a sender that may still land.
                    let now = now_ms();
                    let mut waits: Vec<Option<DirtyReadWait>> = vec![];
                    for v in &violations {
                        waits.push(match (v.dirty, v.sender) {
                            (true, Some(s)) => dirty_read_wait(db, policy, s, now)?,
                            _ => None,
                        });
                    }
                    let stallable = policy.rules.get("dirty_read").and_then(|r| r.options.contention) == Some("stall") && waits.iter().all(Option::is_some);
                    if stallable {
                        let names = uniq(violations.iter().map(|v| v.symbol.clone())).join(", ");
                        let ids = uniq(waits.iter().filter_map(|w| w.as_ref().unwrap().wait_for));
                        let labels = uniq(waits.iter().map(|w| w.as_ref().unwrap().label.clone()));
                        let reason = format!("waiting for {} to land: your change uses {names} as their uncommitted change has it (dirty read)", labels.join(", "));
                        if let Some(d) = a.defer(ids, reason)? {
                            return Ok(Some(d));
                        }
                    }
                    a.notify(&report, &found)?;
                    let n = found.len();
                    let shown = found.iter().take(3).map(|f| f.message.as_str()).collect::<Vec<_>>().join("; ");
                    return reject_or_offer(
                        &mut a,
                        &selection,
                        format!("{} rest{} on interfaces {target} doesn't have: {shown}{}", plural(n, "line"), if n == 1 { "s" } else { "" }, if n > 3 { "; …" } else { "" }),
                        "findings",
                    );
                }
            }
        }

        // The second lander, on the candidate itself: calls on the target that this change of a function's signature,
        // name or return breaks (write_skew, outgoing direction).
        if !opts.force && policy.landing.validate && direction_on(&policy.rules, "outgoing") {
            let broken = broken_callers(db, cwd, &txn, &target_tip, Some(&candidate))?;
            let mut outgoing = breaks_callers_findings(txn.id, &broken, target, &target_tip, Severity::High);
            // Text files without a parser: headings and keys the change removes that the target's new lines use.
            let refs = broken_references(db, cwd, &txn, &target_tip, Some(&candidate))?;
            outgoing.extend(breaks_references_findings(txn.id, &refs, target, &target_tip, Severity::High));
            let outgoing = apply_rules(&policy.rules, outgoing);
            // A check too large to finish in its budget says so, as a warning.
            for f in outgoing.iter().filter(|f| f.precision == "unchecked" && !blocks(f)) {
                if !a.res.warnings.iter().any(|w| w.precision == "unchecked") {
                    a.res.warnings.push(f.clone());
                }
            }
            let found: Vec<Finding> = outgoing.into_iter().filter(blocks).collect();
            if !found.is_empty() {
                a.res.blocking = found.clone();
                a.notify(&report, &found)?;
                let shown = found.iter().take(3).map(|f| f.message.as_str()).collect::<Vec<_>>().join("; ");
                let what = broken_what(&found.iter().collect::<Vec<_>>());
                return reject_or_offer(&mut a, &selection, format!("your change breaks {what} on {target}: {shown}{}", if found.len() > 3 { "; …" } else { "" }), "findings");
            }
        }

        // Work no hook saw has no reads for the stale-read rule: its own lines that refer to a heading or key the
        // target removed are found on the candidate (write_skew, incoming direction, by names).
        if !opts.force && policy.landing.validate && direction_on(&policy.rules, "incoming") && a.res.uncaptured {
            let refs = crate::breaksrefs::broken_incoming_references(db, cwd, &txn, &target_tip, Some(&candidate))?;
            let incoming = crate::breaksrefs::incoming_references_findings(txn.id, &refs, target, &target_tip);
            let found: Vec<Finding> = apply_rules(&policy.rules, incoming).into_iter().filter(blocks).collect();
            if !found.is_empty() {
                a.res.blocking = found.clone();
                a.notify(&report, &found)?;
                let shown = found.iter().take(3).map(|f| f.message.as_str()).collect::<Vec<_>>().join("; ");
                return reject_or_offer(&mut a, &selection, format!("{target} changed what your change refers to: {shown}{}", if found.len() > 3 { "; …" } else { "" }), "findings");
            }
        }

        let run_checks = |res: &mut LandResult| -> Option<String> {
            res.checks = vec![];
            // Built in, before the project's checks: git's conflict markers in the files this landing changes.
            if policy.landing.conflict_markers {
                let run = conflict_marker_check(&dir, &target_tip, policy);
                // Shown only when it fails: a landing without markers reads as it always did.
                if !run.ok {
                    let why = format!("conflict markers in the files it changes: {}", run.output.lines().take(3).collect::<Vec<_>>().join("; "));
                    res.checks.push(run);
                    return Some(why);
                }
            }
            for (command, source) in &check_list {
                let run = run_command(command, &dir, policy.landing.timeout_ms, source);
                let ok = run.ok;
                let why = (!ok).then(|| check_failure(&run, policy.landing.timeout_ms));
                res.checks.push(run);
                if let Some(why) = why {
                    return Some(why);
                }
            }
            None
        };
        let skip_checks = opts.probe && opts.skip_checks;
        if skip_checks {
            a.res.checks_skipped = true;
        }
        let mut round = 0;
        loop {
            let failed = if skip_checks { None } else { run_checks(&mut a.res) };
            let Some(failed) = failed else { break };
            // maximal: group inference. The last kept unit isn't publishable without its held successors: group it with
            // them (so hold it too) and rebuild. A failing tip has no successors: the checks fail for the work itself.
            let Some(sel) = selection.as_ref().filter(|_| maximal && round < MAX_GROUP_ROUNDS) else { return reject_or_offer(&mut a, &selection, failed, "check") };
            let kept_idx: HashSet<usize> = sel.kept.iter().map(|k| k.index).collect();
            let last = units_now()?.iter().rfind(|u| u.checkpoints.iter().all(|c| kept_idx.contains(&c.index))).cloned();
            let after: Vec<_> = match &last {
                Some(last) => {
                    let li = last.checkpoints.last().unwrap().index;
                    sel.held.iter().filter(|(c, _)| c.index > li).cloned().collect()
                }
                None => vec![],
            };
            let Some(last) = last.filter(|_| !after.is_empty()) else { return reject_or_offer(&mut a, &selection, failed, "check") };
            let shorts = after.iter().map(|(c, _)| c.commit.chars().take(7).collect::<String>()).collect::<Vec<_>>().join(", ");
            for cp in &last.checkpoints {
                group_held.insert(cp.index, format!("{failed} without held {shorts}: grouped with {} (inferred)", if after.len() == 1 { "it" } else { "them" }));
            }
            let previous = selection.clone();
            let Some(b) = build_max(&mut a.res, &group_held)? else { return reject_or_offer(&mut a, &previous, format!("{failed}; no smaller set of checkpoints passes"), "check") };
            selection = if b.held.is_empty() { None } else { Some(as_selection(b)) };
            candidate = git(&dir, &["rev-parse", "HEAD"])?;
            a.res.candidate = Some(candidate.clone());
            round += 1;
        }

        if opts.dry_run {
            a.res.result = "would-land";
            a.res.reason = None;
            if let Some(sel) = &selection {
                // Only part of the branch would land: say which part.
                a.res.landed_checkpoints = sel.kept.iter().map(|k| k.commit.clone()).collect();
                a.res.held = held_of(&sel.held);
            }
            return Ok(Some(a.res.clone()));
        }

        // Compare-and-swap the target, from the validated tip only (the candidate's parent).
        match target_ref.swap(&target_tip, &candidate) {
            Swap::Done => {}
            Swap::Elsewhere { .. } => return a.moved(), // someone landed first: validate again
            Swap::Locked { lock, waited, at } => {
                let secs = waited.as_secs_f64();
                return a.reject(
                    format!("could not advance {target}{}: another git process holds {lock} (still held after {secs} s; when it is gone, land again)", in_place(at)),
                    "precondition",
                );
            }
            Swap::Failed { error, at } => return a.reject(format!("could not advance {target}{}: {error}", in_place(at)), "precondition"),
        }

        if let Some(sel) = &selection {
            // Partially landed: the transaction stays open with its held checkpoints.
            a.res.result = "partial";
            a.res.landed_checkpoints = sel.kept.iter().map(|k| k.commit.clone()).collect();
            a.res.held = held_of(&sel.held);
            a.res.reason = Some(format!(
                "landed {}; held {}: rebase onto {target} (the landed ones drop out) and recover the rest",
                plural(sel.kept.len(), "checkpoint"),
                plural(sel.held.len(), "checkpoint")
            ));
            let base = report.snapshot.base.clone();
            let cause = selection_cause;
            // The target has moved: from here on a store error doesn't undo that, so it is reported, not returned.
            let recorded = in_tx(db, |db| {
                record(db, opts, &a.res, base.as_deref(), started_at, cause, &a.write_set)?;
                let held: Vec<&str> = a.res.held.iter().map(|h| h.commit.as_str()).collect();
                db.insert_txn_event(txn.id, "partial", now_ms(), Some(&json!({ "landed": candidate, "target": target, "kept": a.res.landed_checkpoints, "held": held })))?;
                a.reserve_if_starving(db, cause)
            });
            if let Err(e) = recorded {
                a.res.unrecorded.push(format!("the partial landing itself: {}. {target} has the landed checkpoints; mascc's landing history doesn't", store_trouble(&e)));
            }
            if policy.landing.warn {
                let (n, err) = notify_others(db, ctx, &txn, target, policy);
                a.res.notified += n;
                if let Some(e) = err {
                    a.res.unrecorded.push(not_warned(&e));
                }
            }
            target_ref.landed();
            return Ok(Some(a.res.clone()));
        }

        // Landed.
        a.res.result = "landed";
        a.res.reason = None;
        let base = report.snapshot.base.clone();
        // The target has moved: from here on a store error doesn't undo that, so it is reported, not returned.
        let recorded = in_tx(db, |db| {
            record(db, opts, &a.res, base.as_deref(), started_at, "landed", &a.write_set)?;
            release_reservations(db, &task_key_of(&txn), now_ms(), "landed")?;
            db.set_txn_status(
                txn.id,
                "committed",
                now_ms(),
                Some(&json!({ "landed": candidate, "target": target, "strategy": policy.landing.strategy, "via": opts.by.as_deref().unwrap_or(LANDED_BY_DEFAULT) })),
            )?;
            if policy.landing.accumulate {
                let mut existing: HashSet<String> = accumulated_checks(db)?.into_iter().map(|(c, _)| c).collect();
                for cmd in &opts.accept {
                    if !existing.contains(cmd) && !policy.landing.checks.contains(cmd) {
                        add_gate_check(db, cmd, txn.id, now_ms())?;
                        existing.insert(cmd.clone());
                    }
                }
            }
            Ok(())
        });
        if let Err(e) = recorded {
            a.res.unrecorded.push(format!(
                "the landing itself: {}. {target} has it; the store still has this work open until a mascc command sees {branch} in {target} and records it as done",
                store_trouble(&e)
            ));
        }
        if policy.landing.warn {
            let (n, err) = notify_others(db, ctx, &txn, target, policy);
            a.res.notified = n;
            if let Some(e) = err {
                a.res.unrecorded.push(not_warned(&e));
            }
        }
        target_ref.landed();
        Ok(Some(a.res.clone()))
    })();
    mascc_stig_git::candidate::remove(&ctx.data_dir, cwd, &dir);
    out
}

/// " in <where>", where the swap was tried, or nothing.
fn in_place(at: Option<String>) -> String {
    at.map(|h| format!(" in {h}")).unwrap_or_default()
}

/// What went wrong with the store after the target moved, as a clause ("the mascc store was busy: …").
fn store_trouble(e: &Error) -> String {
    match e {
        Error::Store(mascc_stig_store::StoreError::Busy { waited_ms, out_of_time, .. }) => {
            if *out_of_time {
                "the mascc store was busy (other mascc processes held its write lock, and the time to wait for it had run out)".into()
            } else {
                format!("the mascc store was busy (other mascc processes held its write lock for more than {} s)", (*waited_ms as f64 / 1000.0).round())
            }
        }
        e => format!("the mascc store failed: {e}"),
    }
}

/// What outgoing findings say the change breaks, by the kind of the files that define what it removed or changed:
/// "calls" (code), "links and references" (pages), "uses of those settings" (settings files), or a mix.
fn broken_what(found: &[&Finding]) -> &'static str {
    mascc_stig_lang::names::update_what(found.iter().map(|f| f.def_path.as_deref().or(f.path.as_deref()).unwrap_or("")).filter(|p| !p.is_empty()))
}

fn not_warned(e: &Error) -> String {
    format!("some warnings to other agents about this landing: {}. Their own landings still validate against the new target", store_trouble(e))
}

/// After a landing, tell other open transactions what the new target means for them. The warnings queued, and the
/// first error if some work couldn't be told (the others still are).
pub fn notify_others(db: &Db, ctx: &RepoContext, landed: &TxnRow, target: &str, policy: &Policy) -> (i64, Option<Error>) {
    let mut queued = 0;
    let mut first_err: Option<Error> = None;
    let mode = |wt: &str| match policy_for(ctx, Some(wt)) {
        Ok(p) => refresh_mode(&p),
        Err(_) => crate::refresh::RefreshMode::Auto,
    };
    let open = match db.list_txns(Some("open"), None) {
        Ok(v) => v,
        Err(e) => return (0, Some(e.into())),
    };
    for t in open {
        if t.id == landed.id || t.policy != "branch" || !workspaces::exists(&t.workspace) {
            continue;
        }
        let told = check_txn(db, ctx, &t, target, false, SiModes::of(policy), false).and_then(|report| {
            in_tx(db, |db| {
                Ok(enqueue_finding_notifications(db, &report, &NotifyOpts { min_severity: Severity::Medium, now: now_ms(), repo_cwd: None, refresh_mode: Some(&mode), relevance_lines: None })?.queued)
            })
        });
        match told {
            Ok(n) => queued += n,
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    (queued, first_err)
}

/// Open transactions ready to land (clean workspace, commits not on the target), oldest branch tip first.
pub fn landable(db: &Db, ctx: &RepoContext, target: &str) -> Result<Vec<TxnRow>> {
    let cwd = ctx.cwd();
    let Some(target_tip) = workspaces::target(ctx, None, target).tip() else { return Ok(vec![]) };
    let mut ready: Vec<(TxnRow, i64)> = vec![];
    for t in db.list_txns(Some("open"), None)? {
        if t.branch.as_deref() == Some(target) || !workspaces::exists(&t.workspace) || t.workspace.kind == mascc_stig_core::workspace::ATTACHED {
            continue;
        }
        let tip = match &t.branch {
            Some(b) => rev_parse(&cwd, &format!("refs/heads/{b}")),
            None => workspaces::head(&t.workspace), // detached: adopted when it lands
        };
        let Some(tip) = tip else { continue };
        if commits_between(&cwd, &target_tip, &tip).is_empty() {
            continue;
        }
        if workspaces::status(&t.workspace).as_deref() != Some("") {
            continue;
        }
        let time = git_maybe(&cwd, &["log", "-1", "--format=%ct", &tip]).and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
        ready.push((t, time));
    }
    ready.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.id.cmp(&b.0.id)));
    Ok(ready.into_iter().map(|(t, _)| t).collect())
}

// ---------------------------------------------------------------- the SDK's adapters (src/sdk.ts MasccImpl)

/// One landing of `txn` (re-read: an earlier landing may have changed it), with the landing policy reloaded and the
/// lifecycle synced first (src/sdk.ts landTxn). Returns the result and the policy it ran under.
pub fn land_txn(db: &Db, ctx: &RepoContext, txn: &TxnRow, here: &str, opts: &LandOptions) -> Result<(LandResult, Policy)> {
    let policy = crate::check::landing_policy(ctx, here, &opts.target)?;
    crate::check::sync(db, ctx, &opts.target, now_ms())?; // a sender may have landed or been abandoned
    let current = db.get_txn(txn.id)?.ok_or_else(|| Error::Msg(format!("no work with id {}", txn.id)))?;
    let r = land(db, ctx, &current, &policy, opts)?;
    Ok((r, policy))
}

/// Close a transaction as done (commit) or dropped (abort), recording the tips for later analyses. Returns the number
/// of reservations released (abort with `release`).
pub fn close_txn(db: &Db, ctx: &RepoContext, txn: &TxnRow, commit: bool, reason: Option<&str>, release: bool) -> Result<i64> {
    let tip = workspaces::head(&txn.workspace);
    let recorded = db.get_workspace(&txn.workspace.id)?.and_then(|w| w.target);
    let setup = db.get_meta("target")?;
    let policy = crate::check::policy_for(ctx, None).ok();
    let target = mascc_stig_git::target::integration_target(
        &ctx.repo,
        &mascc_stig_git::target::TargetHints {
            recorded: recorded.as_deref(),
            configured: policy.as_ref().and_then(|p| p.target.as_deref()),
            setup: setup.as_deref(),
            branch: txn.branch.as_deref(),
            ..Default::default()
        },
    );
    let target_tip = target.and_then(|t| rev_parse(ctx.cwd(), &format!("refs/heads/{t}")));
    in_tx(db, |db| {
        let mut detail = json!({ "explicit": true, "reason": reason, "tip": tip, "target_tip": target_tip });
        if release {
            detail["release"] = json!(true);
        }
        db.set_txn_status(txn.id, if commit { "committed" } else { "aborted" }, now_ms(), Some(&detail))?;
        Ok(if !commit && release { release_reservations(db, &task_key_of(txn), now_ms(), reason.unwrap_or("released"))? } else { 0 })
    })
}

/// What a prepare decided: the fields of `mascc prepare --json`.
#[derive(Debug, Clone)]
pub struct PrepareOutcome {
    pub txn_id: i64,
    pub prepared: bool,
    pub target: String,
    pub base: Option<String>,
    pub blocking: Vec<Finding>,
    pub findings: Vec<Finding>,
    /// No hook and no observation saw this work: judged from its diff alone, stale reads not checked.
    pub uncaptured: bool,
}

/// `prepare()`'s sentence, as `commit()` has one: one sentence a harness can show a person as it is.
/// Prepared: "The changes are ready to land in <target> (validated; its checks run when it lands)."; not: "The changes
/// are not ready to land in <target>: <the main reason>." (the first sentence of the most severe blocking finding, with
/// its path in front when the message lacks it), then "(and <n> more problems)" when there are more.
pub fn prepare_summary(prepared: bool, target: &str, blocking: &[&Finding]) -> String {
    if prepared {
        return format!("The changes are ready to land in {target} (validated; its checks run when it lands).");
    }
    let mut worst: Vec<&&Finding> = blocking.iter().collect();
    worst.sort_by_key(|f| std::cmp::Reverse(f.severity)); // stable: the first of the most severe
    let reasons: Vec<String> = worst
        .iter()
        .map(|f| {
            let m = first_sentence(&f.message);
            match &f.path {
                Some(p) if !m.contains(p.as_str()) => format!("{p}: {m}"),
                _ => m,
            }
        })
        .collect();
    let main = reasons.first().cloned().unwrap_or_else(|| "its validation failed".into());
    let more = match reasons.len().saturating_sub(1) {
        0 => String::new(),
        n => format!(" (and {n} more {})", if n == 1 { "problem" } else { "problems" }),
    };
    format!("The changes are not ready to land in {target}: {main}{more}.")
}

impl PrepareOutcome {
    pub fn summary(&self) -> String {
        prepare_summary(self.prepared, &self.target, &self.blocking.iter().collect::<Vec<_>>())
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "txnId": self.txn_id, "prepared": self.prepared, "target": self.target, "base": self.base, "summary": self.summary(),
            "blocking": self.blocking.iter().map(Finding::to_json).collect::<Vec<_>>(),
            "findings": self.findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
        });
        if self.uncaptured {
            v["readsRecorded"] = json!(false);
        }
        v
    }
}

/// Two-phase commit's prepare (src/sdk.ts prepareTxn): from the landing's validation of `report`, record the work as
/// prepared against the target tip it was validated against when no finding blocks it, else as not prepared. The work
/// stays open either way; preparing renews its lease.
pub fn prepare_txn(db: &Db, ctx: &RepoContext, report: &TxnReport, target: &str) -> Result<PrepareOutcome> {
    let txn = &report.txn;
    let landing = crate::check::landing_policy(ctx, &ctx.cwd(), target)?;
    let is_blocking = mascc_stig_core::diagnostic::blocking_in(Some(&landing));
    let blocking: Vec<Finding> = report.findings.iter().filter(|f| is_blocking(f)).cloned().collect();
    let base = report.snapshot.target_tip.clone();
    let now = now_ms();
    let ttl = policy_for(ctx, Some(txn.locator())).map(|p| p.lease_ttl_ms).unwrap_or_else(|_| mascc_stig_core::policy::default_policy().lease_ttl_ms);
    let head = if blocking.is_empty() { workspaces::head(&txn.workspace) } else { None }; // git before the store transaction
    in_tx(db, |db| {
        if blocking.is_empty() {
            crate::prepared::record_prepared(db, txn.id, target, base.as_deref(), head.as_deref(), now)?;
        } else {
            crate::prepared::record_unprepared(db, txn.id, now, "prepare failed validation", None)?;
        }
        // Preparing is activity of the work: it renews its lease, and makes an expired work active again.
        db.renew_lease(txn.id, now, ttl)?;
        Ok(())
    })?;
    let uncaptured = workspaces::uncaptured(db, txn.id);
    Ok(PrepareOutcome { txn_id: txn.id, prepared: blocking.is_empty(), target: target.into(), base, blocking, findings: report.findings.clone(), uncaptured })
}

/// The command a conflict-marker check is shown as.
pub const MARKER_CHECK: &str = "conflict markers";

/// Where a file has git's conflict markers, in the shape git writes them: a `<<<<<<< ` line, then a `=======` line,
/// then a `>>>>>>> ` line (a diff3 `||||||| ` line may stand between the first two). Each: (line of the `<<<<<<<`,
/// its text). A line of `=======` alone (a Markdown heading's underline) or a quoted marker is not a conflict.
pub fn conflict_markers(text: &str) -> Vec<(usize, String)> {
    let mut out = vec![];
    let mut open: Option<(usize, String)> = None;
    let mut sep = false;
    for (i, line) in text.split('\n').enumerate() {
        let l = line.strip_suffix('\r').unwrap_or(line);
        if l.starts_with("<<<<<<< ") || l == "<<<<<<<" {
            open = Some((i + 1, l.to_string()));
            sep = false;
        } else if open.is_some() && l == "=======" {
            sep = true;
        } else if sep && (l.starts_with(">>>>>>> ") || l == ">>>>>>>") {
            out.extend(open.take());
            sep = false;
        }
    }
    out
}

/// landing.conflict_markers: the files the candidate in `dir` changes from `target_tip` (but those
/// `landing.conflict_markers.exempt` names) have no conflict markers. As a check run (source `markers`): its output
/// is one `<file>:<line>: <marker line>` per conflict.
fn conflict_marker_check(dir: &str, target_tip: &str, policy: &Policy) -> CheckRun {
    let started = Instant::now();
    let files = git_maybe(dir, &["diff", "--name-only", "--no-renames", "--diff-filter=AMR", target_tip, "HEAD"]).unwrap_or_default();
    let mut found: Vec<String> = vec![];
    for f in files.split('\n').filter(|f| !f.is_empty()) {
        if policy.landing.markers_exempt(f) {
            continue;
        }
        let Ok(bytes) = std::fs::read(Path::new(dir).join(f)) else { continue };
        if bytes.contains(&0) {
            continue; // binary
        }
        for (line, text) in conflict_markers(&String::from_utf8_lossy(&bytes)) {
            found.push(format!("{f}:{line}: {text}"));
        }
    }
    CheckRun {
        command: MARKER_CHECK.into(),
        source: "markers",
        ok: found.is_empty(),
        code: Some(if found.is_empty() { 0 } else { 1 }),
        ms: started.elapsed().as_millis() as i64,
        timed_out: false,
        output: found.join("\n"),
    }
}

/// What an abort did.
#[derive(Debug, Clone)]
pub struct AbortOutcome {
    pub id: i64,
    pub released: bool,
    pub readers: Vec<i64>,
    pub queued: i64,
}

/// `mascc abort` (src/sdk.ts abortTxn): the work ends as aborted, its write locks go, its task's reservation too unless
/// `redo`, and every open work that read its unlanded changes is warned (src/aborted.ts).
pub fn abort_txn(db: &Db, ctx: &RepoContext, txn: &TxnRow, reason: Option<&str>, redo: bool) -> Result<AbortOutcome> {
    let released = close_txn(db, ctx, txn, false, reason, !redo)?;
    let (readers, queued, _withdrawn) = in_tx(db, |db| Ok(mascc_stig_store::lease::reader_notices(db, txn.id, now_ms(), true)?))?;
    Ok(AbortOutcome { id: txn.id, released: released > 0, readers, queued: queued as i64 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_run_in_a_shell_with_the_candidate_marker() {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path().to_str().unwrap();
        let ok = run_command("echo out; echo err >&2; test \"$MASCC_CANDIDATE\" = 1", cwd, 10_000, "policy");
        assert!(ok.ok && !ok.timed_out);
        assert_eq!(ok.code, Some(0));
        assert_eq!(ok.output, "out\nerr\n");
        let bad = run_command("exit 3", cwd, 10_000, "accept");
        assert!(!bad.ok);
        assert_eq!(bad.code, Some(3));
        assert_eq!(check_failure(&bad, 10_000), "check failed: exit 3 (exit 3)");
    }

    #[test]
    fn a_check_that_runs_too_long_is_killed_with_its_children() {
        let d = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let r = run_command("sleep 30 & sleep 30; wait", d.path().to_str().unwrap(), 300, "setup");
        assert!(t0.elapsed() < Duration::from_secs(10), "killed, children too");
        assert!(r.timed_out && !r.ok);
        assert_eq!(r.code, None);
        assert!(r.output.starts_with("[timed out after 0s]\n"), "{}", r.output);
        assert_eq!(check_failure(&r, 300), "setup timed out after 300ms: sleep 30 & sleep 30; wait");
        assert_eq!(check_failure(&r, 20 * 60_000), "setup timed out after 20m: sleep 30 & sleep 30; wait");
    }

    #[test]
    fn deadline_survives_ignored_term_and_inherited_pipes() {
        let d = tempfile::tempdir().unwrap();
        for (cmd, timeout) in [("trap '' TERM; sleep 8; exit 0", true), ("sleep 3 & exit 0", false)] {
            let r = run_command(cmd, d.path().to_str().unwrap(), 500, "setup");
            assert_eq!(r.timed_out, timeout);
            assert_eq!(r.ok, !timeout);
            assert!(r.ms < 2500, "{r:?}");
        }
    }

    #[test]
    fn long_output_keeps_its_end() {
        let d = tempfile::tempdir().unwrap();
        let r = run_command("i=0; while [ $i -lt 6000 ]; do echo line$i; i=$((i+1)); done", d.path().to_str().unwrap(), 10_000, "policy");
        assert!(r.output.starts_with('…'));
        assert_eq!(r.output.encode_utf16().count(), 2001);
        assert!(r.output.ends_with("line5999\n"));
    }

    #[test]
    fn json_drops_what_is_absent() {
        let t = TxnRow {
            id: 4,
            workspace: mascc_stig_core::Workspace { id: "ws-1".into(), repository: "r".into(), kind: GIT_WORKTREE.into(), machine: "local".into(), locator: "/w".into() },
            branch: Some("b".into()),
            base_commit: None,
            status: "open".into(),
            began_at: None,
            ended_at: None,
            policy: "branch".into(),
            task_key: None,
            began_rev: None,
            ended_rev: None,
            lease_expires_at: None,
            lease_rev: None,
            host: None,
            host_id: None,
            current_host: None,
        };
        let mut r = LandResult::new(&t, "main", 1);
        let v = r.to_json();
        assert_eq!(v["result"], "rejected");
        assert_eq!(v["attempts"], 0);
        assert!(v.get("readVersion").is_none() && v.get("adopted").is_none() && v.get("checksSkipped").is_none() && v.get("prepared").is_none());
        r.checks_skipped = true;
        assert_eq!(r.to_json()["checksSkipped"], true);
        assert!(r.public_json().get("checksSkipped").is_none(), "publicLandResult drops it");
    }

    #[test]
    fn conflict_markers_in_the_shape_git_writes() {
        let merge = "a\n<<<<<<< HEAD\nmine\n=======\ntheirs\n>>>>>>> b1e11db (Auto-commit by alice)\nb\n";
        assert_eq!(conflict_markers(merge), vec![(2, "<<<<<<< HEAD".to_string())]);
        let diff3 = "<<<<<<< ours\nx\n||||||| base\ny\n=======\nz\n>>>>>>> theirs\r\n";
        assert_eq!(conflict_markers(diff3).len(), 1);
        assert!(conflict_markers("Title\n=======\n").is_empty(), "a heading's underline");
        assert!(conflict_markers("<<<<<<< HEAD\nonly the start\n").is_empty(), "an unfinished shape");
        assert!(conflict_markers("> <<<<<<< HEAD\n=======\n>>>>>>> x\n").is_empty(), "a quoted marker");
        assert!(conflict_markers("<<<<<<<< eight\n=======\n>>>>>>> x\n").is_empty(), "eight is not git's");
    }
}
