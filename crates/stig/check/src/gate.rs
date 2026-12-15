//! The landing check's validation: step 1 of `mascc land`, shared with `mascc check` and `mascc prepare` so that
//! their findings agree.
//! `mascc land` itself is `crate::land`, which calls `validate_work` and the candidate's rules directly;
//! `landing_validation` is the same step 1 as one call (examples/landing_check.rs).

use std::collections::HashSet;

use mascc_stig_core::rules::{apply_rules, blocks, direction_on, rule_on};
use mascc_stig_core::types::Other;
use mascc_stig_core::{Finding, Policy, Severity, TxnRow};
use crate::gitcache::diff_hunks;
use mascc_stig_git::git::{changed_files, merge_base};
use mascc_stig_lang::parse::{can_parse_source, lang_for, parse_scope, symbols_ready};
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs, Resolution};

use crate::breakscallers::{breaks_callers_findings, broken_callers};
use crate::breaksrefs::{breaks_references_findings, broken_references};
use crate::check::{check_txn, SiModes, TxnReport};
use crate::compat::judgement_text;
use crate::peek::{dependency_findings, Repair};
use crate::resting::{check_resting, RestingOpts, RestingViolation};
use crate::si::{peer_form, sort_by_severity, OwnedWork};
use crate::{Db, RepoContext, Result};

/// Findings the read-version rule (landing.reads: read-set) replaces.
const READ_SET_REPLACES: &[&str] = &["stale_read", "write_skew", "dirty_read"];

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn from16(u: &[u16]) -> String {
    String::from_utf16_lossy(u)
}

/// Where two one-line texts differ: `-old`, `+new`, each the differing span with a little context on each side.
pub fn span_diff(a: &str, b: &str) -> Vec<String> {
    let (a, b) = (utf16(a), utf16(b));
    let mut i = 0;
    while i < a.len() && i < b.len() && a[i] == b[i] {
        i += 1;
    }
    let mut j = 0;
    while j < a.len() - i && j < b.len() - i && a[a.len() - 1 - j] == b[b.len() - 1 - j] {
        j += 1;
    }
    let from = i.saturating_sub(12);
    let part = |s: &[u16]| {
        let end = (s.len() as i64 - j as i64 + 12).min(s.len() as i64).max(0) as usize;
        let more = (s.len() as i64 - j as i64 + 12) < s.len() as i64;
        format!("{}{}{}", if from > 0 { "…" } else { "" }, from16(&s[from.min(end)..end]), if more { "…" } else { "" })
    };
    let mut out = vec![];
    if i < a.len() - j {
        out.push(format!("-{}", part(&a)));
    }
    if i < b.len() - j {
        out.push(format!("+{}", part(&b)));
    }
    out
}

fn clip16(s: &str, max: usize, keep: usize) -> String {
    let u = utf16(s);
    if u.len() > max {
        format!("{}…", from16(&u[..keep]))
    } else {
        s.to_string()
    }
}

/// A resting violation as a gate finding: what the agent has to fix, named by line.
pub fn resting_finding(txn_id: i64, v: &RestingViolation, target: &str, target_tip: &str) -> Finding {
    let line = clip16(&v.line, 160, 159);
    let clip = |s: Option<&str>| match s {
        None => "nothing".to_string(),
        Some(s) => format!("`{}`", clip16(s, 70, 69)),
    };
    let sender = v.sender.map(|s: i64| s.to_string()).unwrap_or_else(|| "?".into());
    let source = match v.rests_on.as_str() {
        "notice" => format!("txn #{sender}'s uncommitted version"),
        "peek" => format!(
            "txn #{sender}'s unlanded version, {}",
            if v.peek_source.as_deref() == Some("warning") { "shown in a warning" } else { "which you read" }
        ),
        "rebase" => "the version your rebase or merge brought in".into(),
        "read" => "the version you read".into(),
        _ => "your workspace's version".into(),
    };
    let j = v.judgement.as_ref();
    let use_ = j.is_some_and(|j| !j.use_.is_empty());
    let message = if v.kind == "interface-write" {
        if use_ {
            format!("{}: `{line}` (a concurrent change): {}: update that use", v.file, judgement_text(j.unwrap(), "your change", "that line"))
        } else {
            format!(
                "{}: `{line}` (a concurrent change) uses {} as {}; your change makes it {}: update that use",
                v.file,
                v.symbol,
                clip(v.rest_iface.as_deref()),
                clip(v.target_iface.as_deref())
            )
        }
    } else if use_ {
        let written = if v.dirty || v.rests_on == "peek" || v.rests_on == "notice" { format!("(written against {source}) ") } else { String::new() };
        format!("{}: `{line}` {written}— {}", v.file, judgement_text(j.unwrap(), target, "your line"))
    } else if v.rest_iface.is_some() && v.target_iface.is_some() && clip(v.rest_iface.as_deref()) == clip(v.target_iface.as_deref()) {
        let diff = j.and_then(|j| j.diff.clone()).unwrap_or_else(|| span_diff(v.rest_iface.as_deref().unwrap(), v.target_iface.as_deref().unwrap()));
        let changed: Vec<String> = diff.iter().map(|l| format!("`{}`", clip16(l, 80, 79))).collect();
        format!(
            "{}: `{line}` uses {} as in {source}, but {target} changed it: {}{}",
            v.file,
            v.symbol,
            changed.iter().take(3).cloned().collect::<Vec<_>>().join(", "),
            if changed.len() > 3 { ", …" } else { "" }
        )
    } else {
        format!("{}: `{line}` uses {} as {} ({source}), but {target} has {}", v.file, v.symbol, clip(v.rest_iface.as_deref()), clip(v.target_iface.as_deref()))
    };
    let mut f = Finding::new("read_version_mismatch", v.severity.unwrap_or(Severity::High), txn_id, &message);
    f.path = Some(v.file.clone());
    f.precision = "symbol".into();
    f.other = Some(if v.dirty && v.sender.is_some() {
        Other { txn_id: v.sender, ..Default::default() }
    } else {
        Other { commits: Some(vec![target_tip.to_string()]), ..Default::default() }
    });
    f.symbols = Some(vec![format!("{} (signature)", v.symbol)]);
    f.def_path = Some(v.def_file.clone());
    if let Some(d) = j.and_then(|j| j.diff.clone()) {
        f.diff = Some(d);
    }
    f
}

/// Two findings that say the same thing (the candidate's rules can repeat the primary read-version rule's).
fn finding_key(f: &Finding) -> String {
    mascc_stig_core::json::stringify(&serde_json::json!([f.kind, f.path, f.lines.map(|(a, b)| vec![a, b]), f.message]))
}

/// What `validate_work` found: the report, the dependency findings, and what the read-version rule replaced.
pub struct Validation {
    pub report: TxnReport,
    pub peeks: Vec<Finding>,
    pub replaced: Vec<Finding>,
}

/// Options of `validate_work`: the commit validated (`branch_tip`), its merge base with `target_now` (the target tip
/// validated against).
pub struct WorkOpts<'a> {
    pub mb: Option<&'a str>,
    pub branch_tip: &'a str,
    pub target_now: &'a str,
    pub force: bool,
    pub live: bool,
}

/// The landing's validation (its step 1), shared by `mascc land`, `mascc check` and `mascc prepare`: snapshot isolation
/// (check_txn), the read-version rule's primary half (landing.reads: read-set), and the dependencies on other works'
/// unlanded changes. The caller opens the parse scope.
pub fn validate_work(db: &Db, ctx: &RepoContext, txn: &TxnRow, policy: &Policy, target: &str, o: &WorkOpts) -> Result<Validation> {
    // At the isolation level the work began under (crate::policy_watch).
    let policy = &*crate::policy_watch::for_work(db, txn, policy)?;
    let cwd = ctx.cwd();
    let cwd = cwd.as_str();
    let (mb, branch_tip, target_now) = (o.mb, o.branch_tip, o.target_now);
    let mut replaced: Vec<Finding> = vec![];
    let mut report = check_txn(db, ctx, txn, target, o.live, SiModes::of(policy), false)?;
    if policy.landing.reads == "read-set" && symbols_ready() && rule_on(&policy.rules, "read_version_mismatch", None) {
        if let (Some(mb), false) = (mb, o.force) {
            let r = check_resting(db, cwd, txn, mb, branch_tip, target_now, None, None, &RestingOpts::default())?;
            report.findings.extend(r.violations.iter().map(|v| resting_finding(txn.id, v, target, target_now)));
        }
        if symbols_ready() {
            let keep = |f: &Finding| -> bool {
                if !READ_SET_REPLACES.contains(&f.kind.as_str()) {
                    return true;
                }
                let Some(path) = f.path.as_deref() else { return true };
                if f.kind == "write_skew" && (f.direction.as_deref() == Some("outgoing") || f.symbols.as_ref().is_some_and(|s| s.iter().any(|x| x.ends_with(" (returns)")))) {
                    return true;
                }
                let Some(lang) = lang_for(path) else { return true };
                ![mb, Some(branch_tip), Some(target_now)]
                    .iter()
                    .all(|tip| tip.is_none_or(|tip| can_parse_source(&mascc_stig_git::batch::show(cwd, &format!("{tip}:{path}")).unwrap_or_default(), lang)))
            };
            let all = std::mem::take(&mut report.findings);
            for f in all {
                if keep(&f) {
                    report.findings.push(f);
                } else {
                    replaced.push(f);
                }
            }
        }
    }
    // Code built on another work's unlanded changes, read (the SDK's read, a Read in its workspace) or shown in a warning.
    struct Added {
        f: String,
        text: String,
        ranges: Vec<(i64, i64)>,
    }
    let added: std::cell::OnceCell<Vec<Added>> = std::cell::OnceCell::new();
    let added_lines = || {
        added.get_or_init(|| {
            let files = mb.map(|mb| changed_files(cwd, mb, branch_tip)).unwrap_or_default();
            files
                .into_iter()
                .filter_map(|f| {
                    lang_for(&f)?;
                    let text = mascc_stig_git::batch::show(cwd, &format!("{branch_tip}:{f}"))?;
                    let ranges = diff_hunks(cwd, mb.unwrap(), branch_tip, &f).into_iter().map(|h| h.new).filter(|r| r.1 >= r.0).collect();
                    Some(Added { f, text, ranges })
                })
                .collect()
        })
    };
    let used: std::cell::OnceCell<NameRefs> = std::cell::OnceCell::new();
    let used_refs = || {
        used.get_or_init(|| {
            let (c, bt) = (cwd.to_string(), branch_tip.to_string());
            let mut r = NameRefs::new(Some(Box::new(move |rel: &str| mascc_stig_git::batch::show(&c, &format!("{bt}:{rel}")))));
            for a in added_lines() {
                let ranges: Vec<[usize; 2]> = a.ranges.iter().map(|(s, e)| [*s as usize, *e as usize]).collect();
                r.add(&a.f, &a.text, Lines::Ranges(&ranges), AddOpts::default());
            }
            r
        })
    };
    let target_text = |def_path: &str| mascc_stig_git::batch::show(cwd, &format!("{target_now}:{def_path}"));
    let uses = |def_path: &str, qualname: &str| -> Resolution { used_refs().resolves(def_path, qualname, &[target_text(def_path).as_deref()]) };
    let lines_using = |def_path: &str, qualname: &str| -> Vec<(String, String)> {
        let mut seen: HashSet<String> = HashSet::new();
        let tt = target_text(def_path);
        used_refs()
            .uses(def_path, qualname, &[tt.as_deref()])
            .into_iter()
            .filter(|u| u.how == Resolution::Yes)
            .filter(|u| seen.insert(format!("{}:{}", u.path, u.line)))
            .map(|u| {
                let text = added_lines().iter().find(|a| a.f == u.path).map(|a| a.text.clone()).unwrap_or_default();
                let line = text.split('\n').nth(u.line.wrapping_sub(1)).map(|l| mascc_stig_lang::js::trim(l).to_string()).unwrap_or_default();
                (u.path.clone(), line)
            })
            .collect()
    };
    let added_text = || -> HashSet<String> {
        let mut out = HashSet::new();
        for a in added_lines() {
            let lines: Vec<&str> = a.text.split('\n').collect();
            for (s, e) in &a.ranges {
                let (s, e) = ((*s - 1).max(0) as usize, (*e as usize).min(lines.len()));
                for l in lines.iter().take(e).skip(s) {
                    let t = mascc_stig_lang::js::trim(l);
                    if !t.is_empty() {
                        out.insert(t.to_string());
                    }
                }
            }
        }
        out
    };
    let judged: HashSet<i64> =
        report.findings.iter().filter(|f| f.kind == "dirty_read" || f.kind == "read_version_mismatch").filter_map(|f| f.other.as_ref().and_then(|o| o.txn_id)).collect();
    let peeks = if o.force {
        vec![]
    } else {
        let landed = |rel: &str| target_text(rel);
        let snapshot_reads = policy.landing.reads == "snapshot";
        let covered = |peer: i64| snapshot_reads || judged.contains(&peer);
        let repair = Repair { cwd, target: target_now, lines: &lines_using };
        let work: std::cell::OnceCell<Vec<OwnedWork>> = std::cell::OnceCell::new();
        let work = || {
            work.get_or_init(|| {
                added_lines()
                    .iter()
                    .map(|a| OwnedWork { path: a.f.clone(), content: a.text.clone(), lines: a.ranges.iter().flat_map(|(s, e)| (*s..=*e).map(|l| l as usize)).collect() })
                    .collect()
            })
        };
        let pf = |def_path: &str, peer_text: &str, name: &str| peer_form(def_path, target_text(def_path).as_deref(), Some(peer_text), name, work(), false);
        dependency_findings(
            db,
            txn,
            target,
            &landed,
            policy.landing.reads == "read-set" && symbols_ready(),
            &uses,
            &covered,
            Some(&repair),
            Some(&pf),
            Some(&added_text),
        )?
    };
    report.findings.extend(peeks.iter().cloned());
    Ok(Validation { report, peeks, replaced })
}

/// The landing's rules that judge the candidate (the target with the work merged in): the read-version rule's
/// interface-write half, and write skew's outgoing direction on every call the target has. Every finding, with its
/// rule's level; none when validation is off.
pub fn candidate_findings(db: &Db, ctx: &RepoContext, txn: &TxnRow, policy: &Policy, target: &str, branch_tip: &str, target_tip: &str, candidate: &str) -> Result<Vec<Finding>> {
    if !policy.landing.validate {
        return Ok(vec![]);
    }
    let cwd = ctx.cwd();
    let mut out = vec![];
    if policy.landing.reads == "read-set" && rule_on(&policy.rules, "read_version_mismatch", None) {
        if let Some(from) = merge_base(&cwd, target_tip, branch_tip) {
            let r = check_resting(db, &cwd, txn, &from, branch_tip, target_tip, None, Some(candidate), &RestingOpts { snapshot: Some(Some(from.clone())), ..Default::default() })?;
            out.extend(r.violations.iter().map(|v| resting_finding(txn.id, v, target, target_tip)));
        }
    }
    if direction_on(&policy.rules, "outgoing") {
        let broken = broken_callers(db, &cwd, txn, target_tip, Some(candidate))?;
        out.extend(breaks_callers_findings(txn.id, &broken, target, target_tip, Severity::High));
        let refs = broken_references(db, &cwd, txn, target_tip, Some(candidate))?;
        out.extend(breaks_references_findings(txn.id, &refs, target, target_tip, Severity::High));
    }
    // Work no hook saw has no reads for the stale-read rule: its own lines that refer to a name the target removed are
    // found from the diff.
    if direction_on(&policy.rules, "incoming") && crate::workspaces::uncaptured(db, txn.id) {
        let refs = crate::breaksrefs::broken_incoming_references(db, &cwd, txn, target_tip, Some(candidate))?;
        out.extend(crate::breaksrefs::incoming_references_findings(txn.id, &refs, target, target_tip));
    }
    Ok(apply_rules(&policy.rules, out))
}

/// The merge a landing would build, as a commit on no ref (git merge-tree): None on a textual conflict. A git that
/// fails otherwise is an error, never a skipped check (its findings would be missing from the answer without a word).
pub fn merge_candidate(cwd: &str, target_tip: &str, branch_tip: &str) -> Result<Option<String>> {
    if target_tip == branch_tip {
        return Ok(None);
    }
    let r = mascc_stig_git::git::run(cwd, &["merge-tree", "--write-tree", "--no-messages", target_tip, branch_tip], &Default::default())
        .map_err(|e| crate::Error::Msg(format!("the landing candidate could not be built: {e}")))?;
    match r.code {
        0 => {}
        1 => return Ok(None),
        _ => return Err(crate::Error::Msg(format!("the landing candidate could not be built: git merge-tree: {}", if r.err.is_empty() { format!("exit {}", r.code) } else { r.err }))),
    }
    let Some(tree) = r.out.split('\n').next().filter(|t| !t.is_empty()) else {
        return Err(crate::Error::Msg("the landing candidate could not be built: git merge-tree wrote no tree".into()));
    };
    mascc_stig_git::git::analysis_commit(cwd, tree, &[target_tip, branch_tip], "mascc: a landing candidate, for validation")
        .map(Some)
        .ok_or_else(|| crate::Error::Msg("the landing candidate could not be built: git commit-tree failed".into()))
}

/// `mascc check` and `mascc prepare`: the landing's validation of this work as if it were committed now (the workspace
/// as a commit), against the target's tip, under the landing policy. Work that has nothing to validate as a commit (no
/// HEAD, not open, no target tip) gets snapshot isolation alone.
pub fn validate_for_check(db: &Db, ctx: &RepoContext, txn: &TxnRow, policy: &Policy, target: &str, live: bool) -> Result<TxnReport> {
    crate::gitcache::scope(|| parse_scope(|| {
        let cwd = ctx.cwd();
        let modes = SiModes::of(policy);
        let target_now = crate::workspaces::target(ctx, Some(&txn.workspace), target).tip();
        let tip = if txn.status == "open" && target_now.is_some() { crate::workspaces::content(&txn.workspace).and_then(|c| c.snapshot()) } else { None };
        let (Some(target_now), Some(tip)) = (target_now, tip) else { return check_txn(db, ctx, txn, target, live, modes, true) };
        let mb = merge_base(&cwd, &target_now, &tip);
        let v = validate_work(db, ctx, txn, policy, target, &WorkOpts { mb: mb.as_deref(), branch_tip: &tip, target_now: &target_now, force: false, live })?;
        let mut report = v.report;
        let candidate = match &mb {
            Some(mb) if *mb != tip => merge_candidate(&cwd, &target_now, &tip)?,
            _ => None,
        };
        if let Some(candidate) = candidate {
            let mut seen: HashSet<String> = report.findings.iter().map(finding_key).collect();
            for f in candidate_findings(db, ctx, txn, policy, target, &tip, &target_now, &candidate)? {
                let k = finding_key(&f);
                if !seen.contains(&k) {
                    seen.insert(k);
                    report.findings.push(f);
                }
            }
        }
        // What the read-version rule replaced is still worth knowing, but it doesn't block the landing: level "warn".
        let shown: Vec<Finding> = apply_rules(&policy.rules, v.replaced)
            .into_iter()
            .map(|mut f| {
                f.level = Some("warn".into());
                f
            })
            .collect();
        let mut findings = apply_rules(&policy.rules, std::mem::take(&mut report.findings));
        findings.extend(shown);
        sort_by_severity(&mut findings);
        report.findings = findings;
        Ok(report)
    }))
}

/// The findings that block: their rule is at "error". None without validation.
pub fn blocking_findings(report: &mut TxnReport, policy: &Policy) -> (Vec<Finding>, usize) {
    if !policy.landing.validate {
        return (vec![], report.findings.len());
    }
    report.findings = apply_rules(&policy.rules, std::mem::take(&mut report.findings));
    let blocking: Vec<Finding> = report.findings.iter().filter(|f| f.kind != "opaque" && blocks(f)).cloned().collect();
    let below = report.findings.len() - blocking.len();
    (blocking, below)
}

/// What the landing check's validation decided for one attempt (src/gate.ts landOnce, step 1, and the candidate's rules).
pub struct LandingValidation {
    pub report: TxnReport,
    /// The findings that block the landing, and how many are below the threshold.
    pub blocking: Vec<Finding>,
    pub below: usize,
    /// The dependency findings (peeks) among the report's.
    pub peeks: Vec<Finding>,
}

/// The landing check's validation of `txn`'s branch tip against the target tip `target_now` (src/gate.ts landOnce,
/// step 1): validate_work, then the rules' levels and what blocks. With a candidate (the merge land built), the
/// candidate's rules too, deduplicated, as land adds them before the checks run.
pub fn landing_validation(
    db: &Db, ctx: &RepoContext, txn: &TxnRow, policy: &Policy, target: &str, branch_tip: &str, target_now: &str, candidate: Option<&str>, force: bool,
) -> Result<LandingValidation> {
    crate::gitcache::scope(|| parse_scope(|| {
        let cwd = ctx.cwd();
        let mb = merge_base(&cwd, target_now, branch_tip);
        let v = validate_work(db, ctx, txn, policy, target, &WorkOpts { mb: mb.as_deref(), branch_tip, target_now, force, live: false })?;
        let mut report = v.report;
        if let (Some(c), false) = (candidate, force) {
            let mut seen: HashSet<String> = report.findings.iter().map(finding_key).collect();
            for f in candidate_findings(db, ctx, txn, policy, target, branch_tip, target_now, c)? {
                let k = finding_key(&f);
                if seen.insert(k) {
                    report.findings.push(f);
                }
            }
        }
        let (blocking, below) = if force { (vec![], report.findings.len()) } else { blocking_findings(&mut report, policy) };
        sort_by_severity(&mut report.findings);
        Ok(LandingValidation { report, blocking, below, peeks: v.peeks })
    }))
}
