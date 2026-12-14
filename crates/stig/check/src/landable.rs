//! Maximal landable sets (`landing.scope: "maximal"`): the gate builds
//! the largest closed set of a branch's checkpoints that is valid on the target one unit at a time, in branch order,
//! on the candidate.

use std::collections::HashMap;

use mascc_stig_core::TxnRow;
use mascc_stig_git::git::git_maybe;

use crate::checkpoints::Checkpoint;
use crate::resting::{check_resting, RestingOpts};
use crate::{Db, Result};

/// One checkpoint, or a declared group (consecutive commits with the same `Mascc-Group: <id>` trailer).
#[derive(Debug, Clone)]
pub struct Unit {
    pub checkpoints: Vec<Checkpoint>,
    pub group: Option<String>,
}

/// The branch's checkpoints as units.
pub fn units_of(cwd: &str, cps: &[Checkpoint]) -> Vec<Unit> {
    let mut units: Vec<Unit> = vec![];
    for c in cps {
        let g = git_maybe(cwd, &["log", "-1", "--format=%(trailers:key=Mascc-Group,valueonly,separator=%x2C)", &c.commit]).unwrap_or_default().trim().to_string();
        let g = (!g.is_empty()).then_some(g);
        match (units.last_mut(), &g) {
            (Some(last), Some(g)) if last.group.as_ref() == Some(g) => last.checkpoints.push(c.clone()),
            _ => units.push(Unit { checkpoints: vec![c.clone()], group: g }),
        }
    }
    units
}

#[derive(Debug, Clone, Default)]
pub struct Built {
    pub kept: Vec<Checkpoint>,
    pub held: Vec<(Checkpoint, String)>,
}

fn short(c: &str) -> &str {
    &c[..c.len().min(7)]
}

/// Options of `build_landable`.
pub struct BuildOpts<'a> {
    pub resting: bool,
    pub snapshot: &'a str,
    pub target_tip: &'a str,
}

/// In the candidate workspace `dir` (at the target tip), cherry-pick the units in order, keeping those that apply and
/// are valid on what's been picked so far. `held`: checkpoint index → why, for units held from the start. `pick` runs
/// git with an identity (Err: the pick failed).
pub fn build_landable(
    db: &Db, repo_cwd: &str, dir: &str, txn: &TxnRow, units: &[Unit], held: &HashMap<usize, String>, pick: &dyn Fn(&[String]) -> std::result::Result<(), String>,
    opts: &BuildOpts,
) -> Result<Built> {
    let mut out = Built::default();
    let label = |u: &Unit| match &u.group {
        Some(g) => format!("group {g}"),
        None => short(&u.checkpoints[0].commit).to_string(),
    };
    let mut held_labels: Vec<String> = vec![];
    for u in units {
        let hold = |out: &mut Built, why: &str| {
            for c in &u.checkpoints {
                out.held.push((c.clone(), why.to_string()));
            }
        };
        if let Some(already) = u.checkpoints.iter().find_map(|c| held.get(&c.index)) {
            let why = if u.checkpoints.len() > 1 && !held.contains_key(&u.checkpoints[0].index) {
                format!("in {}, with a held checkpoint: {already}", label(u))
            } else {
                already.clone()
            };
            hold(&mut out, &why);
            held_labels.push(label(u));
            continue;
        }
        let before = git_maybe(dir, &["rev-parse", "HEAD"]).unwrap_or_default();
        let mut args: Vec<String> = ["cherry-pick", "-x", "--allow-empty", "--keep-redundant-commits"].iter().map(|s| s.to_string()).collect();
        args.extend(u.checkpoints.iter().map(|c| c.commit.clone()));
        if pick(&args).is_err() {
            git_maybe(dir, &["cherry-pick", "--abort"]);
            git_maybe(dir, &["reset", "-q", "--hard", &before]);
            let why = if held_labels.is_empty() { "doesn't apply to the target".to_string() } else { format!("doesn't apply without held {}", held_labels.join(", ")) };
            hold(&mut out, &why);
            held_labels.push(label(u));
            continue;
        }
        if opts.resting {
            let first = &u.checkpoints[0].commit;
            let last = &u.checkpoints.last().unwrap().commit;
            let from = git_maybe(repo_cwd, &["rev-parse", &format!("{first}^")]);
            let after = git_maybe(dir, &["rev-parse", "HEAD"]).unwrap_or_default();
            let r = match &from {
                Some(from) => Some(check_resting(
                    db,
                    repo_cwd,
                    txn,
                    from,
                    last,
                    &before,
                    None,
                    Some(&after),
                    &RestingOpts { unit: true, snapshot: Some(Some(opts.snapshot.to_string())), concurrent_tip: Some(opts.target_tip.to_string()) },
                )?),
                None => None,
            };
            if let Some(v) = r.as_ref().and_then(|r| r.violations.first()) {
                git_maybe(dir, &["reset", "-q", "--hard", &before]);
                let why = if v.kind == "interface-write" {
                    format!(
                        "changes {} to `{}`, but `{}` ({}), landed concurrently, uses `{}`",
                        v.symbol,
                        v.target_iface.as_deref().unwrap_or("nothing"),
                        v.line,
                        v.file,
                        v.rest_iface.as_deref().unwrap_or("nothing")
                    )
                } else {
                    format!(
                        "`{}` ({}) uses {} as `{}`, which {}the target doesn't have",
                        v.line,
                        v.file,
                        v.symbol,
                        v.rest_iface.as_deref().unwrap_or("nothing"),
                        if held_labels.is_empty() { String::new() } else { format!("held {} or ", held_labels.join(", ")) }
                    )
                };
                hold(&mut out, &why);
                held_labels.push(label(u));
                continue;
            }
        }
        out.kept.extend(u.checkpoints.iter().cloned());
    }
    Ok(out)
}
