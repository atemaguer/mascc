//! mascc check: validate this workspace's work (or --all, or --txn) under the landing policy, as
//! `mascc land` would judge it.

use super::out;
use crate::args::{flag, parse_cli, string, Cli, Parsed};
use crate::context::{cwd, locate, require_enabled};
use crate::format::{plural, plural_with, workspace_label, Colors};
use mascc_stig_check::check::{checkpoint_report, land_target, landing_policy, policy_for, report, sync, TxnReport};
use mascc_stig_check::lifecycle::LifecycleChange;
use mascc_stig_check::notify::{enqueue_finding_notifications, NotifyOpts};
use mascc_stig_check::refresh::{refresh_mode, RefreshMode};
use mascc_stig_check::RepoContext;
use mascc_stig_core::diagnostic::{blocking_in, diagnostic_lines, sarif_log, DiagnosticStyle};
use mascc_stig_core::json::pretty;
use mascc_stig_core::{Finding, PolicyError, Severity};
use mascc_stig_store::lease::lease_of;
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{json, Value};

const USAGE: &str = include_str!("../../help/check.txt");

/// mascc's version (the workspace's), for SARIF's tool.driver.version.
fn mascc_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

enum Fail {
    Policy(PolicyError),
    Internal(String),
}

impl From<mascc_stig_check::Error> for Fail {
    fn from(e: mascc_stig_check::Error) -> Self {
        match e {
            mascc_stig_check::Error::Policy(p) => Fail::Policy(p),
            e => Fail::Internal(e.to_string()),
        }
    }
}
impl From<PolicyError> for Fail {
    fn from(e: PolicyError) -> Self {
        Fail::Policy(e)
    }
}
impl From<crate::Error> for Fail {
    fn from(e: crate::Error) -> Self {
        match e {
            crate::Error::Policy(p) => Fail::Policy(p),
            e => Fail::Internal(e.to_string()),
        }
    }
}
impl From<mascc_stig_store::StoreError> for Fail {
    fn from(e: mascc_stig_store::StoreError) -> Self {
        Fail::Internal(e.to_string())
    }
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("target"),
        flag("live"),
        flag("all"),
        string("txn"),
        flag("json"),
        string("format"),
        flag("warn"),
        string("min-severity"),
        flag("quiet"),
        flag("verbose"),
        flag("checkpoints"),
        flag("coalesce"),
    ];
    let p = match parse_cli("check", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    let min = p.str("min-severity").unwrap_or("medium");
    let Some(min_severity) = Severity::parse(min) else {
        eprint!("mascc check: --min-severity must be one of high, medium, low, info\n\n{USAGE}");
        return Ok(2);
    };
    if p.str("min-severity").is_some() && !p.flag("warn") {
        eprint!("mascc check: --min-severity needs --warn\n\n{USAGE}");
        return Ok(2);
    }
    let format = if p.flag("json") { "json" } else { p.str("format").unwrap_or("text") };
    if !matches!(format, "text" | "json" | "sarif") {
        eprint!("mascc check: --format must be one of text, json, sarif\n\n{USAGE}");
        return Ok(2);
    }
    if p.flag("json") {
        if let Some(f) = p.str("format").filter(|f| *f != "json") {
            eprint!("mascc check: --json and --format {f} don't go together\n\n{USAGE}");
            return Ok(2);
        }
    }
    if p.flag("coalesce") && (!p.flag("all") || !p.flag("warn") || p.str("txn").is_some()) {
        eprint!("mascc check: --coalesce needs --all and --warn (and no --txn)\n\n{USAGE}");
        return Ok(2);
    }
    let r = if p.flag("coalesce") { coalesced(&p, format, min_severity) } else { check_run(&p, format, min_severity) };
    match r {
        Ok(code) => Ok(code),
        Err(Fail::Policy(e)) => {
            eprintln!("mascc check: {e}");
            Ok(2)
        }
        Err(Fail::Internal(m)) => {
            eprintln!("mascc check: internal error: {m}");
            Ok(2)
        }
    }
}

struct NotifySummary {
    queued: i64,
    sessions: usize,
    duplicates: i64,
    undeliverable: i64,
}

/// `--coalesce` (the git hooks): one check of every open work at a time per target branch. A check asked for while
/// one runs is one more run of that one, which starts after it ([`mascc_stig_hooks::coalesce`]); this process then exits
/// 0 at once. Each run resolves the repository again, so it sees the workspaces and work as they are then, from the
/// directory of the newest request it serves: the one that asked first may be gone by then (a worktree removed after
/// its branch landed), and a run from there would serve nobody.
///
/// In a clone, its state is published first (a push only when it changed since the last), so the check reads the
/// commit that asked for it. A clone joined to a coordinator on another machine has no store here: it publishes and
/// sends its queued events, and the coordinator, seeing its HEAD moved, runs this check there (spec/hooks.md).
fn coalesced(p: &Parsed, format: &str, min_severity: Severity) -> Result<i32, Fail> {
    if let Some(j) = mascc_stig_git::clone::joined::joined_at(&cwd()) {
        return Ok(match mascc_stig_hooks::remote::flush(&j) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("mascc check: {e}");
                1
            }
        });
    }
    let Some((ctx, db)) = require_enabled()? else { return Ok(2) };
    if ctx.in_clone.is_some() {
        let ws = ctx.here();
        if let mascc_stig_core::workspace::Published::Failed(e) = mascc_stig_git::clone::wip::publish_now(&ws) {
            mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("mascc check --coalesce: publishing the clone {} ({}): {e}", ws.locator, ws.id));
        }
    }
    let Some(target) = land_target(&db, &ctx, p.str("target"), &ctx.cwd(), None, None)? else {
        eprintln!("mascc check: no target branch found (pass --target <branch>)");
        return Ok(2);
    };
    drop(db);
    let gate = mascc_stig_hooks::coalesce::Coalesce::new(&mascc_stig_hooks::automation::auto_dir(&ctx.data_dir), &format!("check-{target}"));
    let here = cwd().to_string_lossy().into_owned();
    let main = mascc_stig_git::gitinfo::main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    gate.run(&here, |dir| {
        // Where it was asked from, else (gone meanwhile) the repository's main checkout.
        if std::env::set_current_dir(dir).is_err() {
            let _ = std::env::set_current_dir(&main);
        }
        check_run(p, format, min_severity)
    })
    .unwrap_or(Ok(0))
}

fn check_run(p: &Parsed, format: &str, min_severity: Severity) -> Result<i32, Fail> {
    let Some((ctx, db)) = require_enabled()? else { return Ok(2) };
    let root = ctx.cwd();
    let no_target = || {
        eprintln!("mascc check: no target branch found (pass --target <branch>)");
        Ok(2)
    };
    let now = mascc_stig_core::clock::now_ms();
    let live = p.flag("live");
    let explicit = p.str("target");
    let (target, changes, mut reports): (String, Vec<LifecycleChange>, Vec<TxnReport>);
    if !p.flag("all") && p.str("txn").is_none() {
        // This workspace's work (the SDK's Work.reports).
        let wt = locate(&cwd(), &ctx.workspaces).map(|(w, _)| w.to_string_lossy().into_owned()).unwrap_or_else(|| root.clone());
        let branch = mascc_stig_git::target::branch_at(&wt);
        let Some(t) = land_target(&db, &ctx, explicit, &wt, Some(&mascc_stig_git::kinds::id_at(&wt)), branch.as_deref())? else { return no_target() };
        target = t;
        landing_policy(&ctx, &root, &target)?; // an invalid policy fails before anything else
        changes = sync(&db, &ctx, &target, mascc_stig_core::clock::now_ms())?;
        let mut open = db.list_txns(Some("open"), Some(&mascc_stig_git::kinds::id_at(wt.as_str())))?;
        if open.is_empty() {
            // No hook opened work here: the workspace's commits are its work, judged from their diff.
            if let Some(ws) = ctx.workspace_of(std::path::Path::new(&wt)) {
                open.extend(mascc_stig_check::workspaces::open_from_diff(&db, &ctx, &ws, &target, now)?);
            }
        }
        reports = open.iter().map(|t| report(&db, &ctx, t, &target, live)).collect::<Result<_, _>>()?;
    } else {
        let one = match p.str("txn") {
            Some(id) => match id.trim().parse::<i64>() {
                Ok(n) => db.get_txn(n)?,
                Err(_) => None,
            },
            None => None,
        };
        let here = one.as_ref().map(|t| t.workspace.locator.clone()).unwrap_or_else(|| root.clone());
        let Some(t) = land_target(&db, &ctx, explicit, &here, one.as_ref().map(|t| t.workspace.id.as_str()), one.as_ref().and_then(|t| t.branch.as_deref()))? else {
            return no_target();
        };
        target = t;
        landing_policy(&ctx, &root, &target)?;
        changes = sync(&db, &ctx, &target, now)?;
        let txns = if let Some(id) = p.str("txn") {
            let t = match id.trim().parse::<i64>() {
                Ok(n) => db.get_txn(n)?,
                Err(_) => None,
            };
            let Some(t) = t else {
                eprintln!("mascc check: no work with id {id}");
                return Ok(2);
            };
            vec![t]
        } else {
            db.list_txns(Some("open"), None)?
        };
        reports = txns.iter().map(|t| report(&db, &ctx, t, &target, live)).collect::<Result<_, _>>()?;
    }
    // Another user's open work, as this command's user may see it (warn.other_users): check --live shows peers' code.
    if live {
        let reader = mascc_stig_core::workspace::this_user();
        for r in reports.iter_mut() {
            r.findings = mascc_stig_live::privacy::screen_findings(&db, &ctx, &reader, std::mem::take(&mut r.findings))?;
        }
    }
    let as_of = db.current_revision()?;
    if p.flag("checkpoints") {
        for r in reports.iter_mut() {
            r.checkpoints = checkpoint_report(&db, &ctx, r)?;
        }
    }
    let notified = if p.flag("warn") {
        // Test only: a sync may bring the target into a workspace between this check's reports and its warnings.
        mascc_stig_git::git_worktree::sync::pause(&ctx.repo.git_dir, mascc_stig_git::git_worktree::sync::PauseAt::Notify, i64::MAX / 2);
        Some(notify_reports(&db, &ctx, &reports, min_severity, now, &root)?)
    } else {
        None
    };

    // Blocking: what would stop a landing, under the landing policy, as land judges. A live finding (another work's
    // uncommitted change, `--live`) blocks nothing now: land judges what landed. It meets the work when the second of
    // the two lands, and is then judged as landed.
    let landing = landing_policy(&ctx, &root, &target).ok();
    let landing_blocks = blocking_in(landing.as_ref());
    let is_blocking = |f: &Finding| !f.live && landing_blocks(f);
    let blocking: usize = reports.iter().map(|r| r.findings.iter().filter(|f| is_blocking(f)).count()).sum();

    if p.flag("quiet") {
        // nothing: errors only
    } else if format == "json" {
        let mut transactions = vec![];
        for r in &reports {
            let mut o = r.to_json();
            let current = db.get_txn(r.txn.id)?.unwrap_or_else(|| r.txn.clone());
            let l = lease_of(&db, &current)?;
            let m = o.as_object_mut().unwrap();
            m.insert("lease".into(), json!({"state": l.state, "expiresAt": l.expires_at, "renewedAt": l.renewed_at}));
            m.insert(
                "findings".into(),
                Value::Array(
                    r.findings
                        .iter()
                        .map(|f| {
                            let mut j = f.to_json();
                            j.as_object_mut().unwrap().insert("asOf".into(), json!(as_of));
                            j
                        })
                        .collect(),
                ),
            );
            transactions.push(o);
        }
        let mut outv = serde_json::Map::new();
        outv.insert("target".into(), json!(target));
        outv.insert("revision".into(), json!(as_of));
        outv.insert("blocking".into(), json!(blocking));
        outv.insert("lifecycle".into(), Value::Array(changes.iter().map(|c| c.to_json()).collect()));
        outv.insert("transactions".into(), Value::Array(transactions));
        if let Some(n) = &notified {
            outv.insert("warnings".into(), json!({"queued": n.queued, "sessions": n.sessions, "duplicates": n.duplicates, "undeliverable": n.undeliverable}));
        }
        out(&format!("{}\n", pretty(&Value::Object(outv))));
    } else if format == "sarif" {
        let all: Vec<Finding> = reports.iter().flat_map(|r| r.findings.iter().cloned()).collect();
        let log = sarif_log(&all, &root, &mascc_version(), Some(&target), Some(&is_blocking));
        out(&format!("{}\n", pretty(&log)));
    } else {
        let explicit = p.flag("all") || p.str("txn").is_some();
        if live && !explicit && !p.flag("verbose") {
            // The question an agent asks (does anything concern me, does anything block my landing): answered first.
            out(&render_live(&db, &reports, &target, &is_blocking)?);
        } else {
            out(&render(&reports, &changes, &target, explicit, &Colors::auto(), &is_blocking, p.flag("verbose")));
        }
        if let Some(n) = &notified {
            out(&format!(
                "queued {} for {}; {}; {} undeliverable\n",
                plural(n.queued, "warning"),
                plural(n.sessions as i64, "session"),
                plural(n.duplicates, "duplicate"),
                n.undeliverable
            ));
        }
    }
    Ok(if blocking > 0 { 1 } else { 0 })
}

/// Queue every report's findings as notifications, in one write transaction.
fn notify_reports(db: &SqliteStore, ctx: &RepoContext, reports: &[TxnReport], min_severity: Severity, now: i64, repo_cwd: &str) -> Result<NotifySummary, Fail> {
    let mode_for = |wt: &str| -> RefreshMode {
        match policy_for(ctx, Some(wt)) {
            Ok(p) => refresh_mode(&p),
            Err(_) => RefreshMode::Auto,
        }
    };
    let lines_for = |wt: &str| -> bool { policy_for(ctx, Some(wt)).is_ok_and(|p| p.warn.relevance == "lines") };
    let mut err: Option<mascc_stig_check::Error> = None;
    let r = db.with_tx(|db| {
        let mut sum = NotifySummary { queued: 0, sessions: 0, duplicates: 0, undeliverable: 0 };
        let mut sessions: Vec<String> = vec![];
        for r in reports {
            let n = match enqueue_finding_notifications(db, r, &NotifyOpts { min_severity, now, repo_cwd: Some(repo_cwd), refresh_mode: Some(&mode_for), relevance_lines: Some(&lines_for) }) {
                Ok(n) => n,
                Err(e) => {
                    let m = e.to_string();
                    err = Some(e);
                    return Err(mascc_stig_store::StoreError::Other(m));
                }
            };
            sum.queued += n.queued;
            sum.duplicates += n.duplicates;
            sum.undeliverable += n.undeliverable;
            for s in n.recipients {
                if !sessions.contains(&s) {
                    sessions.push(s);
                }
            }
        }
        sum.sessions = sessions.len();
        Ok(sum)
    });
    match (r, err) {
        (_, Some(e)) => Err(e.into()),
        (Ok(s), None) => Ok(s),
        (Err(e), None) => Err(e.into()),
    }
}

/// `path:lines` (`src/a.py:4-6`, `src/a.py:4`), the path alone, or nothing for a finding about no file.
pub(crate) fn place(path: Option<&str>, lines: Option<(i64, i64)>) -> Option<String> {
    let p = path.filter(|p| !p.is_empty() && *p != ".")?;
    Some(match lines {
        Some((a, b)) if b > a => format!("{p}:{a}-{b}"),
        Some((a, _)) if a > 0 => format!("{p}:{a}"),
        _ => p.to_string(),
    })
}

/// `check --live` for this workspace, as an agent reads it: a verdict first ("Nothing blocks your landing; 3 things
/// from 2 works." or "1 thing blocks your landing: …"), then one group per other work (`path:lines  severity  what
/// [kind]`), then how to see a work's change. Left out (they are in --verbose): informational findings, `opaque`
/// coverage, snapshot ids, counters and `fix:` lines.
fn render_live(db: &SqliteStore, reports: &[TxnReport], target: &str, is_blocking: &dyn Fn(&Finding) -> bool) -> Result<String, Fail> {
    if reports.is_empty() {
        return Ok("Nothing blocks your landing: no open work in this workspace.\n".into());
    }
    let shown = |f: &&Finding| f.severity != Severity::Info && f.kind != "opaque";
    let findings: Vec<&Finding> = reports.iter().flat_map(|r| r.findings.iter()).filter(shown).collect();
    // Group by the other work: an open work by its plain name, a landed change by the target, else this work's own.
    let mut groups: Vec<(String, Option<String>, Vec<&Finding>)> = Vec::new();
    for f in &findings {
        let other = f.other.as_ref();
        let (name, from) = match other.and_then(|o| o.txn_id).map(|t| db.get_txn(t)).transpose()?.flatten() {
            Some(t) if t.status == "open" => {
                let w = mascc_stig_live::peek::PeerWork { txn_id: Some(t.id), workspace: t.workspace.clone(), branch: t.branch.clone(), who: String::new() };
                let short = t.branch.clone().unwrap_or_else(|| t.workspace.short_name());
                (mascc_stig_live::peek::plain_name(Some(db), &w)?, Some(short))
            }
            Some(t) if t.status == "committed" => (format!("landed on {target}"), None),
            Some(t) => (format!("{} ({})", t.workspace.short_name(), if t.status == "aborted" { "dropped" } else { t.status.as_str() }), None),
            None if other.and_then(|o| o.commits.as_ref()).is_some_and(|c| !c.is_empty()) => (format!("landed on {target}"), None),
            None => match other.and_then(|o| o.workspace.as_deref()) {
                Some(w) => (format!("workspace {}", w.trim_end_matches('/').rsplit('/').next().unwrap_or(w)), None),
                None => ("your work".to_string(), None),
            },
        };
        match groups.iter_mut().find(|g| g.0 == name) {
            Some(g) => g.2.push(f),
            None => groups.push((name, from, vec![f])),
        }
    }
    let line = |f: &Finding| -> String {
        let at = place(f.path.as_deref(), f.lines).map(|p| format!("{p}  ")).unwrap_or_default();
        let msg = mascc_stig_core::diagnostic::message_text(f);
        let first = msg.split('\n').next().unwrap_or("");
        format!("  {at}{}  {first}  [{}]", f.severity.as_str(), f.kind)
    };
    let blocking: Vec<&&Finding> = findings.iter().filter(|f| is_blocking(f)).collect();
    let things = |n: usize| if n == 1 { "1 thing".to_string() } else { format!("{n} things") };
    let works = groups.iter().filter(|g| g.0 != "your work").count();
    let from_works = match works {
        0 => String::new(),
        1 => " from 1 other work".to_string(),
        n => format!(" from {n} other works"),
    };
    // High findings about another open work's uncommitted change: they don't block now (it has not landed), but the
    // two changes meet when the second of you lands. The verdict says so, not a bare "Nothing blocks".
    let high = groups.iter().filter(|g| g.1.is_some()).flat_map(|g| g.2.iter()).filter(|f| f.severity == Severity::High && !is_blocking(f)).count();
    let mut out: Vec<String> = Vec::new();
    out.push(match (blocking.len(), findings.len()) {
        (0, 0) => "Nothing blocks your landing; nothing else concerns your work.".to_string(),
        (0, n) if high > 0 => format!("Nothing blocks your landing yet; {}: {}.", high_count(high, n, &things(n), &from_works), SECOND_LANDS[usize::from(high > 1)]),
        (0, n) => format!("Nothing blocks your landing; {}{from_works}.", things(n)),
        (b, _) => {
            let f = blocking[0];
            let at = place(f.path.as_deref(), f.lines).map(|p| format!("{p}: ")).unwrap_or_default();
            let msg = mascc_stig_core::diagnostic::message_text(f);
            let more = if b > 1 { format!(" (and {} more)", b - 1) } else { String::new() };
            format!("{} {} your landing{more}: {at}{}", things(b), if b == 1 { "blocks" } else { "block" }, msg.split('\n').next().unwrap_or(""))
        }
    });
    for (name, _, fs) in &groups {
        out.push(String::new());
        out.push(format!("{name}:"));
        for f in fs {
            out.push(line(f));
        }
    }
    let sees: Vec<String> = groups.iter().filter_map(|g| g.1.as_ref()).map(|w| format!("`mascc diff --from {w}`")).collect();
    if !sees.is_empty() {
        out.push(String::new());
        out.push(format!("Their changes: {}. Everything, with fixes: `mascc check --live --verbose`.", sees.join(", ")));
    }
    Ok(format!("{}\n", out.join("\n")))
}

/// What a non-blocking high-severity overlap with unlanded work means, for one (`[0]`) or several (`[1]`).
pub const SECOND_LANDS: [&str; 2] = ["whoever of you lands second will have to resolve it", "whoever of you lands second will have to resolve them"];

/// `1 high-severity thing from 1 other work`, `3 things from 2 other works, 1 of them high-severity`: `high` of `n`
/// things (`all`: `n` in words), `from`: ` from <m> other works` or empty.
pub fn high_count(high: usize, n: usize, all: &str, from: &str) -> String {
    if high == n {
        let (num, word) = all.split_once(' ').unwrap_or((all, ""));
        format!("{num} high-severity {word}{from}")
    } else {
        format!("{all}{from}, {high} of them high-severity")
    }
}

fn short(oid: Option<&str>) -> String {
    match oid {
        Some(o) => o.chars().take(7).collect(),
        None => "—".into(),
    }
}

fn detail_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".into(),
        None => "undefined".into(),
        Some(x) => mascc_stig_core::json::stringify(x),
    }
}

fn render(reports: &[TxnReport], changes: &[LifecycleChange], target: &str, explicit: bool, c: &Colors, is_blocking: &dyn Fn(&Finding) -> bool, verbose: bool) -> String {
    let mut lines: Vec<String> = vec![];
    for ch in changes {
        let (what, why) = match ch.change {
            "committed" => (c.green("committed"), format!("integrated into {target}")),
            "aborted" => (c.dim("aborted"), detail_str(&ch.detail, "reason")),
            _ => (
                c.cyan("synced"),
                format!("snapshot {} → {}", short(Some(&detail_str(&ch.detail, "from"))), short(Some(&detail_str(&ch.detail, "to")))),
            ),
        };
        lines.push(c.dim(&format!("txn #{} {what} ({why})", ch.txn_id)));
    }
    if !changes.is_empty() {
        lines.push(String::new());
    }
    if reports.is_empty() {
        lines.push(if explicit { "no open work".into() } else { "no open work in this workspace (use --all to show every workspace)".into() });
        return format!("{}\n", lines.join("\n"));
    }
    let sev_color = |s: Severity, t: &str| match s {
        Severity::High => c.red(t),
        Severity::Medium => c.yellow(t),
        Severity::Low => c.blue(t),
        Severity::Info => c.dim(t),
    };
    let dim = |t: &str| c.dim(t);
    for r in reports {
        let t = &r.txn;
        let s = &r.snapshot;
        let parent = std::path::Path::new(t.locator()).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into());
        lines.push(format!("{}  {}  {}", c.bold(&format!("txn #{}", t.id)), workspace_label(Some(t.locator()), t.branch.as_deref()), c.dim(&parent)));
        let concurrent = s.concurrent_commits.len() as i64;
        let syncs = if r.refreshes > 0 {
            c.dim(&format!(
                "  ({}{})",
                plural_with(r.refreshes, "sync", "syncs"),
                if r.refreshes_by_mascc > 0 { format!(", {} by mascc", r.refreshes_by_mascc) } else { String::new() }
            ))
        } else {
            String::new()
        };
        lines.push(format!(
            "  snapshot  {} → {target}@{}: {}{syncs}",
            short(s.base.as_deref()),
            short(s.target_tip.as_deref()),
            if concurrent > 0 { c.yellow(&plural(concurrent, "concurrent commit")) } else { "up to date".into() }
        ));
        if let Some(pr) = &r.prepared {
            let moved = pr.base.is_some() && s.target_tip.is_some() && pr.base != s.target_tip;
            lines.push(format!(
                "  state     {} against {}@{}{}",
                c.cyan("prepared"),
                pr.target,
                short(pr.base.as_deref()),
                if moved { c.yellow(&format!(" ({} moved since)", pr.target)) } else { String::new() }
            ));
        }
        let cov = &r.coverage;
        let mut parts = vec![plural(cov.calls, "call"), plural(cov.reads, "read"), plural_with(cov.predicates, "search", "searches"), plural(cov.writes, "write")];
        if cov.exec_calls > 0 {
            parts.push(c.yellow(&format!("{} (reads opaque)", plural(cov.exec_calls, "Bash call"))));
        }
        if let Some(n) = cov.predicates_unevaluable.filter(|n| *n > 0) {
            parts.push(c.yellow(&format!("{} not re-checkable", plural_with(n, "search", "searches"))));
        }
        if !cov.unobserved_writes.is_empty() {
            parts.push(c.yellow(&format!("unobserved writes: {}", cov.unobserved_writes.join(", "))));
        }
        lines.push(format!("  observed  {}", parts.join(" · ")));
        let real = r.findings.iter().filter(|f| f.severity != Severity::Info).count();
        // Stale reads of files the work only searched (a search's hits, never a read): one line for all of them.
        let searched = |f: &&mascc_stig_core::Finding| f.kind == "stale_read" && f.message.ends_with(mascc_stig_check::check::SEARCHED_ONLY) && !is_blocking(f);
        for f in r.findings.iter().filter(|f| !searched(f)) {
            lines.extend(diagnostic_lines(f, &DiagnosticStyle { severity: Some(&sev_color), dim: Some(&dim), indent: "  ", target: Some(target), verbose }));
        }
        let mut only: Vec<&str> = r.findings.iter().filter(searched).filter_map(|f| f.path.as_deref()).collect();
        only.dedup();
        if !only.is_empty() {
            let shown = only.iter().take(5).copied().collect::<Vec<_>>().join(", ");
            let more = if only.len() > 5 { format!(" and {} more", only.len() - 5) } else { String::new() };
            lines.push(format!(
                "  {}  {} you only searched changed on {target} since (a search's hits, not reads: {shown}{more})  {}",
                sev_color(Severity::Medium, "medium"),
                plural(only.len() as i64, "file"),
                dim("[stale_read]")
            ));
        }
        let n_blocking = r.findings.iter().filter(|f| is_blocking(f)).count() as i64;
        if real == 0 {
            lines.push(format!("  {} no conflicts under snapshot isolation", c.green("✓")));
        } else if n_blocking > 0 {
            lines.push(format!("  {} (landing would be rejected)", c.red(&plural(n_blocking, "blocking finding"))));
        } else {
            // Every work's block ends with its verdict: an agent reads the last lines.
            lines.push(format!("  {}, none blocking (landing would not be rejected for them)", plural(real as i64, "finding")));
        }
        if let Some(k) = &r.checkpoints {
            lines.push(format!(
                "  checkpoints since {}{}{}:",
                short(Some(&k.base)),
                if k.remapped > 0 { c.dim(&format!(" ({} remapped across a rebase or amend)", plural(k.remapped as i64, "call"))) } else { String::new() },
                if k.unplaced > 0 { c.yellow(&format!(" ({} unplaced → first)", plural(k.unplaced as i64, "call"))) } else { String::new() }
            ));
            for cp in &k.checkpoints {
                let subject: String = js_slice(&cp.subject, 50);
                let tail = format!(
                    "{}: {} r, {} w{}{}",
                    plural(cp.calls, "call"),
                    cp.reads,
                    cp.writes,
                    if cp.notices > 0 { format!(", {}", plural(cp.notices, "notice")) } else { String::new() },
                    if cp.files.is_empty() { String::new() } else { format!("; {}", cp.files.join(", ")) }
                );
                lines.push(format!(
                    "    {}  {}  {}",
                    match &cp.commit {
                        Some(cm) => short(Some(cm)),
                        None => c.dim("·······"),
                    },
                    crate::format::pad_end(&subject, 50),
                    c.dim(&tail)
                ));
            }
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

fn js_slice(s: &str, n: usize) -> String {
    crate::format::js_slice(s, n)
}
