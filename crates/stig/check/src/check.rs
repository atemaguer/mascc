//! The validation of one transaction under snapshot isolation, its report, and the
//! adapters `mascc check` uses to pick the target and the policy and to judge each transaction as `mascc land` would.

use std::collections::HashSet;
use std::path::Path;

use mascc_stig_core::rules::{apply_rules, rule_on, Rules};
use mascc_stig_core::{Coverage, Finding, Policy, PolicyError, TxnRow};
use mascc_stig_git::target::{integration_target, target_policy_text, TargetHints};
use mascc_stig_lang::parse::parse_scope;
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs, Resolution};
use mascc_stig_store::Store;
use serde_json::{json, Value};

use crate::breaches::{breach_findings, Allowances, coverage_stats, opaque_finding};
use crate::breakscallers::{breaks_callers_findings, broken_callers};
use crate::breaksrefs::{breaks_references_findings, broken_references};
use crate::checkpoints::{attribute, attribution_summary, CheckpointSummary};
use crate::lifecycle::{mascc_refresh_count, refresh_count, sync_lifecycle, LifecycleChange, Snapshot};
use crate::peek::dependency_findings;
use crate::prepared::{prepared_state, PreparedState};
use crate::si::{peer_form, sort_by_severity, validate_si, work_lines, OwnedWork, SiOptions};
use crate::symbolic::{read_workspace, show_at};
use crate::{Db, RepoContext, Result};

/// The rules and modes a validation runs under: the landing policy's (`landing.stale_reads`, `ww`, `reads`, `rules`).
#[derive(Debug, Clone, Copy)]
pub struct SiModes<'a> {
    pub stale_reads: &'a str,
    pub ww: &'a str,
    pub reads: Option<&'a str>,
    pub rules: Option<&'a Rules>,
    /// `workspaces.allow_reads`: reads outside the workspace that are not an isolation_violation.
    pub workspaces: Option<&'a mascc_stig_core::policy::WorkspacePolicy>,
}

impl<'a> SiModes<'a> {
    /// The defaults: symbol precision, no rules.
    pub fn defaults() -> SiModes<'static> {
        SiModes { stale_reads: "symbol", ww: "symbol", reads: None, rules: None, workspaces: None }
    }

    pub fn of(policy: &'a Policy) -> SiModes<'a> {
        SiModes {
            stale_reads: policy.landing.stale_reads,
            ww: policy.landing.ww,
            reads: Some(policy.landing.reads),
            rules: Some(&policy.rules),
            workspaces: Some(&policy.workspaces),
        }
    }
}

/// With --checkpoints: the branch's commits since the snapshot base, and what each one's calls did.
#[derive(Debug, Clone)]
pub struct CheckpointReport {
    pub base: String,
    pub tip: String,
    pub checkpoints: Vec<CheckpointSummary>,
    pub remapped: usize,
    pub unplaced: usize,
}

impl CheckpointReport {
    pub fn to_json(&self) -> Value {
        json!({
            "base": self.base, "tip": self.tip, "checkpoints": self.checkpoints.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
            "remapped": self.remapped, "unplaced": self.unplaced,
        })
    }
}

/// One transaction's validation, as `mascc check` reports it.
#[derive(Debug, Clone)]
pub struct TxnReport {
    pub txn: TxnRow,
    pub target: String,
    pub snapshot: Snapshot,
    pub refreshes: i64,
    /// Of those, the ones mascc made itself (automation.sync auto).
    pub refreshes_by_mascc: i64,
    pub coverage: Coverage,
    /// The files the work changed, as mascc counts them (repository-relative, sorted).
    pub write_set: Vec<String>,
    pub findings: Vec<Finding>,
    pub prepared: Option<PreparedState>,
    pub checkpoints: Option<CheckpointReport>,
}

/// A txn row as `SELECT * FROM txn` gives it to the TypeScript build (column order).
pub fn txn_json(t: &TxnRow) -> Value {
    json!({
        "id": t.id, "workspace_root": t.workspace.locator, "branch": t.branch, "base_commit": t.base_commit, "status": t.status,
        "began_at": t.began_at, "ended_at": t.ended_at, "policy": t.policy, "task_key": t.task_key, "began_rev": t.began_rev,
        "ended_rev": t.ended_rev, "lease_rev": t.lease_rev, "lease_expires_at": t.lease_expires_at,
    })
}

impl TxnReport {
    pub fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        o.insert("txn".into(), txn_json(&self.txn));
        o.insert("target".into(), json!(self.target));
        o.insert("snapshot".into(), self.snapshot.to_json());
        o.insert("refreshes".into(), json!(self.refreshes));
        o.insert("refreshesByMascc".into(), json!(self.refreshes_by_mascc));
        o.insert("coverage".into(), self.coverage.to_json());
        o.insert("writeSet".into(), json!(self.write_set));
        o.insert("findings".into(), Value::Array(self.findings.iter().map(|f| f.to_json()).collect()));
        if let Some(p) = &self.prepared {
            o.insert("prepared".into(), p.to_json());
        }
        if let Some(c) = &self.checkpoints {
            o.insert("checkpoints".into(), c.to_json());
        }
        Value::Object(o)
    }
}

pub fn checkpoint_report(db: &Db, ctx: &RepoContext, r: &TxnReport) -> Result<Option<CheckpointReport>> {
    let (Some(base), Some(tip)) = (r.snapshot.base.as_deref(), r.snapshot.tip.as_deref()) else { return Ok(None) };
    let cwd = ctx.cwd();
    let a = attribute(db, &r.txn, &cwd, base, tip)?;
    Ok(Some(CheckpointReport {
        base: base.into(),
        tip: tip.into(),
        checkpoints: attribution_summary(db, &r.txn, &a)?,
        remapped: a.remapped.len(),
        unplaced: a.unplaced.len(),
    }))
}

/// Validate `txn` against `target` (snapshot isolation, breaches, opaque Bash, the outgoing write skew, and the
/// dependencies on other works' unlanded changes), with the rules applied. `uncommitted_reads` false: the landing check
/// judges those itself.
pub fn check_txn(db: &Db, ctx: &RepoContext, txn: &TxnRow, target: &str, live: bool, modes: SiModes, uncommitted_reads: bool) -> Result<TxnReport> {
    crate::gitcache::scope(|| parse_scope(|| check_txn_scoped(db, ctx, txn, target, live, modes, uncommitted_reads)))
}

fn check_txn_scoped(db: &Db, ctx: &RepoContext, txn: &TxnRow, target: &str, live: bool, modes: SiModes, uncommitted_reads: bool) -> Result<TxnReport> {
    let on = |kind: &str, direction: Option<&str>| modes.rules.is_none_or(|r| rule_on(r, kind, direction));
    let reads = match modes.reads {
        Some("read-set") | None => "snapshot",
        Some(r) => r,
    };
    let si = validate_si(
        db,
        ctx,
        txn,
        &SiOptions { target: target.into(), live, stale_reads: modes.stale_reads.into(), ww: modes.ww.into(), reads: reads.into(), phantoms: on("phantom", None) },
    )?;
    let stats = coverage_stats(db, txn)?;
    let coverage = Coverage {
        unobserved_writes: si.unobserved_writes.clone(),
        predicates_evaluated: Some(si.predicates_evaluated),
        predicates_unevaluable: Some(si.predicates_unevaluable),
        ..stats
    };
    let mut findings = si.findings.clone();
    searched_only_reads(db, txn, &mut findings)?;
    if on("isolation_violation", None) {
        let main_root = mascc_stig_git::gitinfo::main_root(&ctx.repo).map(|p| p.to_string_lossy().into_owned());
        let m = main_root.as_deref();
        let read = |root: &str, path: &str| modes.workspaces.is_some_and(|w| w.read_allowed(root, path, m));
        let write = |root: &str, path: &str| modes.workspaces.is_some_and(|w| w.write_allowed(root, path, m));
        // What git ignores in the workspace the path is in (a tracked file never is): nobody's uncommitted work,
        // nothing that lands, nothing landing reads.
        let ignored = |root: &str, paths: &[String]| mascc_stig_git::ignore::ignored_among(root, paths);
        findings.extend(breach_findings(db, txn, &Allowances { read: &read, write: &write, ignored: &ignored })?);
    }
    if let Some(o) = opaque_finding(txn, &coverage) {
        findings.push(o);
    }
    let repo_cwd = ctx.cwd();
    if on("write_skew", Some("outgoing")) && txn.status == "open" {
        if let Some(tt) = si.snapshot.target_tip.as_deref() {
            let broken = broken_callers(db, &repo_cwd, txn, tt, None)?;
            findings.extend(breaks_callers_findings(txn.id, &broken, target, tt, mascc_stig_core::Severity::High));
            let refs = broken_references(db, &repo_cwd, txn, tt, None)?;
            findings.extend(breaks_references_findings(txn.id, &refs, target, tt, mascc_stig_core::Severity::High));
        }
    }
    if uncommitted_reads && on("dirty_read", None) && txn.status == "open" {
        if let (Some(x), Some(b)) = (si.snapshot.target_tip.clone(), si.snapshot.base.clone()) {
            let work: std::cell::OnceCell<Vec<OwnedWork>> = std::cell::OnceCell::new();
            let work = || work.get_or_init(|| work_lines(&repo_cwd, &b, &txn.workspace, &si.write_set));
            let judged: HashSet<Option<i64>> = findings.iter().filter(|f| f.kind == "dirty_read").map(|f| f.other.as_ref().and_then(|o| o.txn_id)).collect();
            let refs: std::cell::OnceCell<NameRefs> = std::cell::OnceCell::new();
            let wt = txn.workspace.clone();
            let uses = |def_path: &str, qualname: &str| -> Resolution {
                let refs = refs.get_or_init(|| {
                    let wt = wt.clone();
                    let mut r = NameRefs::new(Some(Box::new(move |rel: &str| read_workspace(&wt, rel))));
                    for w in work() {
                        r.add(&w.path, &w.content, Lines::Set(&w.lines), AddOpts::default());
                    }
                    r
                });
                refs.resolves(def_path, qualname, &[show_at(&repo_cwd, &x, def_path).as_deref()])
            };
            let added = || -> HashSet<String> {
                let mut out = HashSet::new();
                for w in work() {
                    let t: Vec<&str> = w.content.split('\n').collect();
                    for l in &w.lines {
                        let s = mascc_stig_lang::js::trim(t.get(l.wrapping_sub(1)).copied().unwrap_or(""));
                        if !s.is_empty() {
                            out.insert(s.to_string());
                        }
                    }
                }
                out
            };
            let landed = |rel: &str| show_at(&repo_cwd, &x, rel);
            let covered = |peer: i64| judged.contains(&Some(peer));
            let pf = |def_path: &str, peer_text: &str, name: &str| peer_form(def_path, show_at(&repo_cwd, &x, def_path).as_deref(), Some(peer_text), name, work(), false);
            findings.extend(dependency_findings(db, txn, target, &landed, false, &uses, &covered, None, Some(&pf), Some(&added))?);
        }
    }
    if let Some(r) = modes.rules {
        findings = apply_rules(r, findings);
    }
    sort_by_severity(&mut findings);
    let prepared = prepared_state(db, txn.id)?;
    let mut write_set = si.write_set.clone();
    mascc_stig_git::git::sort_js(&mut write_set);
    Ok(TxnReport {
        txn: txn.clone(),
        target: target.into(),
        snapshot: si.snapshot,
        refreshes: refresh_count(db, txn.id)?,
        refreshes_by_mascc: mascc_refresh_count(db, txn.id)?,
        coverage,
        write_set,
        findings,
        prepared,
        checkpoints: None,
    })
}

// ---------------------------------------------------------------- the SDK's adapters (src/sdk.ts MasccImpl)

/// The policy for work in the workspace at `locator` (its committed policy file there; None: the repository's local
/// policy only).
pub fn policy_for(ctx: &RepoContext, locator: Option<&str>) -> std::result::Result<Policy, PolicyError> {
    // A clone on another machine: its directory is not here (the repository's policy files are what count).
    let locator = locator.filter(|l| !mascc_stig_git::clone::elsewhere(&ctx.data_dir, l));
    mascc_stig_core::load_policy(locator.map(Path::new), &ctx.repo.common_dir)
}

/// The landing policy: from the target's committed tree, with the local one on top.
pub fn landing_policy(ctx: &RepoContext, cwd: &str, target: &str) -> std::result::Result<Policy, PolicyError> {
    // The target as the coordinator has it (a clone's own branch of that name is only as new as its last fetch).
    let _ = cwd;
    let t = target_policy_text(ctx.cwd(), target).map_err(|e| PolicyError(e.0))?;
    mascc_stig_core::policy::load_policy_from_text(t.text.as_deref(), &t.source, &ctx.repo.common_dir)
}

/// The integration branch for `mascc land` and `mascc check`: the routing hint of a branch's policy counts.
pub fn land_target(db: &Db, ctx: &RepoContext, explicit: Option<&str>, here: &str, workspace_id: Option<&str>, branch: Option<&str>) -> Result<Option<String>> {
    let recorded = match workspace_id {
        Some(w) => db.get_workspace(w)?.and_then(|w| w.target),
        None => None,
    };
    let mut configured = policy_for(ctx, None)?.target;
    if explicit.is_none() && recorded.is_none() && configured.is_none() {
        if let Ok(p) = policy_for(ctx, Some(here)) {
            configured = p.target;
        }
    }
    let meta = db.get_meta("target")?;
    Ok(integration_target(
        &ctx.repo,
        &TargetHints { explicit, recorded: recorded.as_deref(), configured: configured.as_deref(), setup: meta.as_deref(), branch },
    ))
}

/// Infer landings and abandoned work from git (src/analysis/lifecycle.ts), after expiring leases.
pub fn sync(db: &Db, ctx: &RepoContext, target: &str, now: i64) -> Result<Vec<LifecycleChange>> {
    mascc_stig_store::lease::expire_leases(db, now)?;
    let mut err: Option<crate::Error> = None;
    let out = db.with_tx(|db| match sync_lifecycle(db, ctx, target, now) {
        Ok(c) => Ok(c),
        Err(e) => {
            let msg = e.to_string();
            err = Some(e);
            Err(mascc_stig_store::StoreError::Other(msg))
        }
    });
    match (out, err) {
        (_, Some(e)) => Err(e),
        (Ok(c), None) => Ok(c),
        (Err(e), None) => Err(e.into()),
    }
}

/// The landing's validation of `txn` against `target` under the landing policy, as `mascc land` judges it: what
/// `mascc check` and `mascc prepare` report.
pub fn report(db: &Db, ctx: &RepoContext, txn: &TxnRow, target: &str, live: bool) -> Result<TxnReport> {
    let policy = landing_policy(ctx, &ctx.cwd(), target)?;
    crate::gate::validate_for_check(db, ctx, txn, &policy, target, live)
}

/// What marks a stale read of a file the work only searched: the end of its message.
pub const SEARCHED_ONLY: &str = " (you only searched it: a search's hits, not a read of the file)";

/// A read by search alone (a Grep's hits, a Glob; the file never opened, nor written) is weaker evidence than a read of
/// the file: a stale read of such a file is at most medium, and says so (`mascc land` folds them into one line).
/// Without this, workers in real use each got ~15 high stale reads on files they had only searched.
fn searched_only_reads(db: &Db, txn: &TxnRow, findings: &mut [mascc_stig_core::Finding]) -> Result<()> {
    if !findings.iter().any(|f| f.kind == "stale_read" && f.path.is_some()) {
        return Ok(());
    }
    let mut st = db.conn().prepare_cached(
        "SELECT r.path, a.mode, c.tool_name FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND a.mode IN ('read', 'write') AND a.workspace_id = ?",
    )?;
    let rows: Vec<(Option<String>, String, Option<String>)> =
        st.query_map(mascc_stig_store::rusqlite::params![txn.id, txn.workspace.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    let mut by_path: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for (path, mode, tool) in rows {
        let Some(path) = path else { continue };
        let search = mode == "read" && matches!(tool.as_deref(), Some("Grep" | "Glob"));
        let e = by_path.entry(path).or_insert(true);
        *e = *e && search;
    }
    for f in findings.iter_mut().filter(|f| f.kind == "stale_read") {
        let Some(p) = &f.path else { continue };
        let only = by_path.iter().any(|(rp, s)| *s && (rp == p || rp.ends_with(&format!("/{p}")))) && !by_path.iter().any(|(rp, s)| !*s && (rp == p || rp.ends_with(&format!("/{p}"))));
        if only {
            if f.severity.rank() > mascc_stig_core::Severity::Medium.rank() {
                f.severity = mascc_stig_core::Severity::Medium;
            }
            if !f.message.ends_with(SEARCHED_ONLY) {
                f.message.push_str(SEARCHED_ONLY);
            }
        }
    }
    Ok(())
}
