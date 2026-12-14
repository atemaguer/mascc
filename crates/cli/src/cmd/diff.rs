//! mascc diff --uncommitted <path | symbol | path:symbol> [--from <work>]: other agents' current code for a file or
//! symbol, before it lands (mascc-stig-live's peek); with --from and no target, the files one other work changed.
//! Reads their workspaces and changes nothing there. When it can write mascc's store, it records the look as a
//! `peeked` event (a `peek` row of source 'command'); looking is not depending: no dependency, no landing order. In a
//! sandbox that can't write the store, the hook records it from the shell call instead.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{cwd, locate, open_store, resolve_context};
use mascc_stig_core::policy::load_policy;
use mascc_stig_git::target::{branch_at, integration_target, TargetHints};
use mascc_stig_git::udiff::{counts, file_diff, format_file_diff, format_stat, hunk_header, hunks, FileDiff, HunkOptions};
use mascc_stig_lang::livesymbols::contracts;
use mascc_stig_lang::parse::lang_for;
use mascc_stig_live::peek::{ago, facts, other_works, peek_at, peek_recorded_for, plain_name, record_peek, work_files, LookKind, PeekOptions, PeerVersion, PeerWork, Reader, UncommittedRead};
use mascc_stig_store::rusqlite::OptionalExtension;
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{json, Map, Value};
use std::path::Path;

const USAGE: &str = include_str!("../../help/diff.txt");

/// Lines of context around each change (`--context`), as git's default.
const CONTEXT: usize = 3;

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [flag("json"), flag("uncommitted"), string("against"), flag("stat"), flag("name-only"), string("from"), string("context"), flag("verbose")];
    let p = match parse_cli("diff", args, &opts, USAGE, true) {
        Cli::Run(p) => p,
        Cli::Exit(c) => return Ok(c),
    };
    let against = p.str("against").unwrap_or("integration").to_string();
    if against != "integration" && against != "workspace" {
        eprint!("mascc diff: --against must be integration or workspace\n\n{USAGE}");
        return Ok(1);
    }
    if p.flag("stat") && p.flag("name-only") {
        eprint!("mascc diff: --stat and --name-only don't go together\n\n{USAGE}");
        return Ok(1);
    }
    let context = match p.str("context").map(|c| c.trim().parse::<usize>()) {
        None => CONTEXT,
        Some(Ok(n)) => n,
        Some(Err(_)) => {
            eprint!("mascc diff: --context takes a number of lines (3 by default)\n\n{USAGE}");
            return Ok(1);
        }
    };
    let from = p.str("from").map(str::to_string);
    // --from is about other works' unlanded code: it implies --uncommitted.
    if !p.flag("uncommitted") && from.is_none() {
        eprint!(
            "mascc diff: only `mascc diff --uncommitted <path | symbol>` (other agents' unlanded code) and `mascc diff --from <work>` are supported; for your own changes, use git diff\n\n{USAGE}"
        );
        return Ok(1);
    }
    if p.positionals.len() > 1 {
        eprint!("mascc diff: give one path or symbol (`path:symbol` for a symbol of one file)\n\n{USAGE}");
        return Ok(1);
    }
    let target = p.positionals.first().cloned();
    let here = cwd();
    let Some(ctx) = resolve_context(&here) else {
        eprintln!("mascc diff: not inside a git repository: run it inside your workspace (your worktree or checkout)");
        return Ok(1);
    };
    if !ctx.is_enabled() {
        eprintln!("mascc diff: mascc is not enabled for this repository (run `mascc setup`)");
        return Ok(1);
    }
    let here_s = here.to_string_lossy().into_owned();
    let root = locate(&here, &ctx.workspaces).map(|l| l.0).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let me = ctx.workspace_at(&root);
    let workspace = me.locator.clone();
    let uncommitted = load_policy(Some(Path::new(&workspace)), &ctx.repo.common_dir).map(|p| p.warn.uncommitted).map_err(|e| crate::Error::Msg(e.to_string()))?;
    if !uncommitted {
        eprintln!("mascc diff: turned off in this repository's policy (warn.uncommitted: false)");
        return Ok(1);
    }
    // A sandboxed agent may not write mascc's store, or even open it: then fall back to git's workspaces.
    let db: Option<SqliteStore> = open_store(&ctx.db_path).ok();
    let mut works: Vec<PeerWork> = match &db {
        Some(db) => other_works(db, &me.id)?,
        None => ctx
            .workspaces
            .iter()
            .map(|w| ctx.workspace_at(w))
            .filter(|w| w.id != me.id)
            .map(|w| {
                let branch = branch_at(&w.locator);
                let who = format!("workspace {}{}", w.short_name(), branch.as_ref().map(|b| format!(", branch {b}")).unwrap_or_default());
                PeerWork { txn_id: None, workspace: w, branch, who }
            })
            .collect(),
    };
    let mut names: Vec<String> = Vec::new();
    for w in &works {
        names.push(plain_name(db.as_ref(), w)?);
    }
    let verbose = p.flag("verbose");
    let now = mascc_stig_core::clock::now_ms();
    if let Some(f) = &from {
        let keep: Vec<bool> = works.iter().zip(&names).map(|(w, n)| matches_from(db.as_ref(), w, n, f)).collect::<crate::Result<_>>()?;
        if !keep.contains(&true) {
            let open = if names.is_empty() { "there is no other open work".to_string() } else { format!("the other open works: {}", names.join("; ")) };
            eprintln!("mascc diff: no other open work matches '{f}' (a workspace, branch, task or agent): {open}");
            return Ok(1);
        }
        let mut k = keep.iter();
        works.retain(|_| *k.next().unwrap_or(&false));
        let mut k = keep.iter();
        names.retain(|_| *k.next().unwrap_or(&false));
    }
    let Some(target) = target else {
        let Some(f) = &from else {
            let open = if names.is_empty() { String::new() } else { format!("; the other open works: {}", names.join("; ")) };
            eprint!("mascc diff: give a path or symbol (`path:symbol` for a symbol of one file), or --from <work> for all of one work's changes{open}\n\n{USAGE}");
            return Ok(1);
        };
        return list_work(db.as_ref(), &ctx, &me, &works, &names, f, p.flag("json"), verbose, now);
    };
    // Each work by its plain name (one open work per workspace).
    let by_workspace: std::collections::HashMap<String, String> = works.iter().zip(&names).map(|(w, n)| (w.workspace.id.clone(), n.clone())).collect();
    let r = peek_at(db.as_ref(), &ctx, &me, &target, &PeekOptions { git: true, cwd: Some(&here_s) }, Some(works))?;
    // The other side of each diff: the peer's integration branch, or this workspace's copy.
    let main = ctx.repo.workspace_root.to_string_lossy().into_owned();
    // A peer whose copy equals the integration branch has no diff: its section says so (None).
    let mut sections: Vec<(&PeerVersion, String, Option<FileDiff>)> = Vec::new();
    for (peer, equal) in r.peers.iter().map(|p| (p, false)).chain(r.equal.iter().map(|p| (p, true))) {
        // A copy equal to the integration branch is said to equal it, whatever --against says.
        let (text, label) = if against == "workspace" && !equal {
            (mascc_stig_check::symbolic::read_workspace(&me, &peer.path), "your workspace".to_string())
        } else {
            let branch = target_of(db.as_ref(), &ctx, peer)?;
            let tip = branch.as_ref().and_then(|b| mascc_stig_git::git::rev_parse(&main, &format!("refs/heads/{b}")));
            (tip.and_then(|t| blob_text(&main, &t, &peer.path)), branch.unwrap_or_else(|| "the integration branch".into()))
        };
        // Another user's work whose code may not be shown: no diff (its text is not there to diff).
        let d = if equal || peer.changed_lines.is_some() {
            None
        } else if peer.private {
            Some(peer_diff(peer, peer.file_text.as_deref(), context))
        } else {
            Some(peer_diff(peer, text.as_deref(), context))
        };
        sections.push((peer, label, d));
    }
    let name_of = |w: &PeerWork| -> String { by_workspace.get(&w.workspace.id).cloned().unwrap_or_else(|| w.workspace.short_name()) };
    if p.flag("json") {
        let mut o = Map::new();
        o.insert("target".into(), json!(r.target));
        o.insert("kind".into(), json!(r.kind));
        o.insert("path".into(), json!(r.path));
        let peers: Vec<Value> = sections
            .iter()
            .filter_map(|(peer, label, d)| {
                if peer.changed_lines.is_some() {
                    // Its text is in its sandbox: its changed lines (in `changedLines`), no diff.
                    let mut m = peer.to_json();
                    m.insert("name".into(), json!(name_of(&peer.work)));
                    m.insert("against".into(), json!(label));
                    m.insert("diff".into(), Value::Null);
                    m.insert("insertions".into(), Value::Null);
                    m.insert("deletions".into(), Value::Null);
                    return Some(Value::Object(m));
                }
                let d = d.as_ref()?;
                let mut m = peer.to_json();
                m.insert("name".into(), json!(name_of(&peer.work)));
                m.insert("against".into(), json!(label));
                m.insert("diff".into(), json!(format_file_diff(d)));
                let c = counts(d);
                m.insert("insertions".into(), json!(c.insertions));
                m.insert("deletions".into(), json!(c.deletions));
                Some(Value::Object(m))
            })
            .collect();
        o.insert("peers".into(), Value::Array(peers));
        // The works that wrote the file but whose copy is the integration branch's: nothing to account for.
        let equal: Vec<Value> = sections
            .iter()
            .filter(|(peer, _, d)| d.is_none() && peer.changed_lines.is_none())
            .map(|(peer, label, _)| {
                let mut m = peer.to_json();
                m.insert("name".into(), json!(name_of(&peer.work)));
                m.insert("against".into(), json!(label));
                Value::Object(m)
            })
            .collect();
        o.insert("equal".into(), Value::Array(equal));
        o.insert("against".into(), json!(against));
        out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Object(o))));
    } else {
        let mode = if p.flag("stat") {
            "stat"
        } else if p.flag("name-only") {
            "name-only"
        } else {
            "patch"
        };
        out(&format_sections(&r, &sections, mode, now, &name_of, verbose, from.as_deref()));
    }
    // A copy equal to the integration branch is no look at anyone's unlanded code: only real changes are recorded, and
    // only those whose text was shown (not a sandboxed work's lines).
    let mut shown = r.clone();
    shown.peers.retain(|p| p.changed_lines.is_none());
    if let (Some(db), false) = (&db, shown.peers.is_empty()) {
        record_look(db, &ctx, &me, &workspace, &shown, now);
    }
    Ok(0)
}

/// Record the look (a `peeked` event, no dependency); the store busy or read-only: the hook records it from the shell
/// call.
fn record_look(db: &SqliteStore, ctx: &mascc_stig_check::RepoContext, me: &mascc_stig_core::Workspace, workspace: &str, r: &UncommittedRead, now: i64) {
    let _ = db.with_tx(|db| {
        let w = mascc_stig_live::txn::where_is(&ctx.repo.workspace_root, &ctx.repo, me);
        let task = std::env::var("MASCC_TASK").ok().filter(|t| !t.is_empty());
        let txn_id = db.open_txn_for(me, w.branch.as_deref(), w.head.as_deref(), now, task.as_deref())?;
        // The agent's shell call that ran this command (its hook recorded the call before it ran).
        let call: Option<(i64, Option<String>)> = db
            .conn()
            .prepare_cached(
                "SELECT id, session_id FROM call WHERE workspace_id = ? AND status = 'pending' AND tool_name = 'Bash' AND (input_json LIKE '%--uncommitted%' OR input_json LIKE '%--from%') AND ts_pre > ?
                   ORDER BY id DESC LIMIT 1",
            )?
            .query_row(mascc_stig_store::rusqlite::params![me.id, now - 10 * 60_000], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((id, _)) = &call {
            if peek_recorded_for(db, *id)? {
                return Ok(());
            }
        }
        let (call_id, session) = match call {
            Some((id, s)) => (Some(id), s),
            None => (None, None),
        };
        record_peek(db, &Reader { txn_id, session_id: session, workspace_root: workspace.to_string() }, r, call_id, now, LookKind::Look)?;
        Ok(())
    });
}

/// The integration branch a peer's work lands on.
fn target_of(db: Option<&SqliteStore>, ctx: &mascc_stig_check::RepoContext, peer: &PeerVersion) -> crate::Result<Option<String>> {
    let recorded = match db {
        Some(db) => db.get_workspace(&peer.work.workspace.id)?.and_then(|w| w.target),
        None => None,
    };
    let configured = match db {
        Some(db) => db.get_meta("target")?,
        None => None,
    };
    Ok(integration_target(&ctx.repo, &TargetHints { recorded: recorded.as_deref(), configured: configured.as_deref(), branch: peer.work.branch.as_deref(), ..Default::default() }))
}

/// Whether `--from <f>` names this work: its workspace (name or directory), branch, task key or title, or agent.
fn matches_from(db: Option<&SqliteStore>, w: &PeerWork, name: &str, f: &str) -> crate::Result<bool> {
    let f = f.trim();
    if f.is_empty() {
        return Ok(false);
    }
    let eq = |s: &str| s == f || s.eq_ignore_ascii_case(f);
    if eq(&w.workspace.short_name()) || eq(w.workspace.locator.trim_end_matches('/')) || w.branch.as_deref().is_some_and(eq) || eq(name) {
        return Ok(true);
    }
    let Some(db) = db else { return Ok(false) };
    let Some(t) = w.txn_id.map(|t| db.get_txn(t)).transpose()?.flatten() else { return Ok(false) };
    if t.task_key.as_deref().is_some_and(eq) {
        return Ok(true);
    }
    // An attached work's labels (agent, title, for whom), and the labels of the agents that worked in it.
    if let Some(v) = db.get_meta(&mascc_stig_git::attached::labels_key(&w.workspace.id))?.and_then(|j| serde_json::from_str::<Value>(&j).ok()) {
        if ["agent", "title", "for"].iter().any(|k| v.get(*k).and_then(Value::as_str).is_some_and(eq)) {
            return Ok(true);
        }
    }
    let labels: Vec<Option<String>> = {
        let mut st = db.conn().prepare_cached(
            "SELECT DISTINCT COALESCE(s.label, ps.label) FROM call c JOIN session s ON s.id = c.session_id LEFT JOIN session ps ON ps.id = s.parent_id WHERE c.txn_id = ?",
        )?;
        let r = st.query_map([t.id], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    Ok(labels.into_iter().flatten().any(|l| eq(&l)))
}

/// `mascc diff --from <work>` without a path: the files the work changed and has not landed, with the lines.
#[allow(clippy::too_many_arguments)]
fn list_work(
    db: Option<&SqliteStore>, ctx: &mascc_stig_check::RepoContext, me: &mascc_stig_core::Workspace, works: &[PeerWork], names: &[String], from: &str, json_out: bool,
    verbose: bool, now: i64,
) -> crate::Result<i32> {
    let main = ctx.repo.workspace_root.to_string_lossy().into_owned();
    let mut text: Vec<String> = Vec::new();
    let mut json_works: Vec<Value> = Vec::new();
    for (w, name) in works.iter().zip(names) {
        let files = work_files(db, ctx, me, w)?;
        // (path, changed lines, insertions and deletions (None: its text is in its sandbox), state)
        let mut rows: Vec<(String, Vec<[i64; 2]>, Option<(usize, usize)>, &'static str)> = Vec::new();
        let mut changed: Option<f64> = None;
        let mut branch: Option<String> = None;
        for f in &files {
            if branch.is_none() {
                branch = target_of(db, ctx, f)?;
            }
            changed = match (changed, f.changed_at) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if let Some(l) = &f.changed_lines {
                rows.push((f.path.clone(), l.iter().map(|[a, b]| [*a as i64, *b as i64]).collect(), None, f.state.unwrap_or("uncommitted")));
                continue;
            }
            let tip = branch.as_ref().and_then(|b| mascc_stig_git::git::rev_parse(&main, &format!("refs/heads/{b}")));
            let old = tip.and_then(|t| blob_text(&main, &t, &f.path));
            let d = file_diff(&f.path, old.as_deref(), f.file_text.as_deref(), &HunkOptions { context: Some(0), ..Default::default() });
            let ranges: Vec<[i64; 2]> = d
                .hunks
                .iter()
                .map(|h| if h.new_lines == 0 { [h.new_start.max(1), h.new_start.max(1)] } else { [h.new_start, h.new_start + h.new_lines - 1] })
                .collect();
            let c = counts(&d);
            rows.push((f.path.clone(), ranges, Some((c.insertions, c.deletions)), f.state.unwrap_or("uncommitted")));
        }
        let state = if rows.is_empty() {
            "nothing unlanded"
        } else if rows.iter().any(|r| r.3 == "uncommitted") {
            "uncommitted"
        } else {
            "committed, not landed"
        };
        let green = files.first().and_then(|f| f.green.clone());
        if json_out {
            json_works.push(json!({
                "name": name,
                "work": {"txnId": w.txn_id, "workspace": w.workspace.locator, "branch": w.branch, "who": w.who},
                "state": if rows.is_empty() { Value::Null } else { json!(state) },
                "changedAt": changed.map(mascc_stig_core::json::num).unwrap_or(Value::Null),
                "against": branch,
                "files": rows.iter().map(|(p, r, c, s)| {
                    let mut f = json!({"path": p, "lines": r, "insertions": c.map(|c| c.0), "deletions": c.map(|c| c.1), "state": s});
                    if c.is_none() {
                        f["precision"] = json!("lines");
                    }
                    f
                }).collect::<Vec<_>>(),
            }));
            continue;
        }
        let mut facts = vec![state.to_string()];
        if !rows.is_empty() {
            facts.push(format!("changed {}", ago(changed, now)));
            if let Some(g) = &green {
                facts.push(format!("tests passed {}, {} their last change", ago(Some(g.at as f64), now), if g.after_last_change { "after" } else { "before" }));
            }
            facts.push(if rows.len() == 1 { "1 file".into() } else { format!("{} files", rows.len()) });
        }
        if !text.is_empty() {
            text.push(String::new());
        }
        let id = if verbose { w.txn_id.map(|t| format!(" [txn #{t}; {}]", w.who)).unwrap_or_default() } else { String::new() };
        text.push(format!("{name}{id}: {}", facts.join("; ")));
        for (p, r, c, s) in &rows {
            let lines = r.iter().map(|[a, b]| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect::<Vec<_>>().join(",");
            let committed = if state == "uncommitted" && *s != "uncommitted" { ", committed" } else { "" };
            match c {
                Some((i, d)) => text.push(format!("{p}:{lines} (+{i} -{d}{committed})")),
                None => text.push(format!("{p}:{lines} (lines only: its text is in its host's sandbox)")),
            }
        }
        // A file's diff, when there is text to show (not for a work whose text is in its sandbox).
        if rows.iter().any(|r| r.2.is_some()) {
            let short = w.branch.clone().unwrap_or_else(|| w.workspace.short_name());
            text.push(format!("Their change to a file: `mascc diff --uncommitted <path> --from {short}`"));
        }
    }
    if json_out {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&json!({"from": from, "works": json_works}))));
    } else {
        out(&format!("{}\n", text.join("\n")));
    }
    // A list of files shows no code: nothing to record.
    Ok(0)
}

/// A file at a commit, byte-exact (a diff must keep the last newline), or None if absent.
fn blob_text(cwd: &str, commit: &str, rel: &str) -> Option<String> {
    mascc_stig_git::git::git_bytes(cwd, &["cat-file", "blob", &format!("{commit}:{rel}")], &[]).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// One peer's change as a file diff, `context` lines around each change: the whole file for a path; for a symbol, the
/// changed lines inside it (old definition → new), or, when it was added or removed, the file's hunks that touch it.
fn peer_diff(p: &PeerVersion, old_text: Option<&str>, context: usize) -> FileDiff {
    let mut whole = file_diff(&p.path, old_text, p.file_text.as_deref(), &HunkOptions { context: Some(context), ..Default::default() });
    let Some(symbol) = &p.symbol else { return whole };
    let was = match (old_text, lang_for(&p.path)) {
        (Some(o), Some(l)) => contracts(o, l).and_then(|m| m.get(p.renamed_from.as_deref().unwrap_or(symbol)).cloned()),
        _ => None,
    };
    if let (Some(was), Some(lines), Some(_), Some(old), Some(file)) = (&was, p.lines, &p.text, old_text, &p.file_text) {
        let slice = |t: &str, r: [usize; 2]| -> String {
            let v: Vec<&str> = t.split('\n').collect();
            let s = r[0].saturating_sub(1).min(v.len());
            v[s..r[1].min(v.len()).max(s)].join("\n")
        };
        let old_lines = slice(old, was.range);
        let new_lines = slice(file, lines);
        whole.hunks = hunks(
            &format!("{old_lines}\n"),
            &format!("{new_lines}\n"),
            &HunkOptions { context: Some(context), old_first_line: Some(was.range[0] as i64), new_first_line: Some(lines[0] as i64) },
        );
        return whole;
    }
    // Added (no old definition) or removed (no new one): the hunks that touch its lines.
    let (old_side, r) = match &was {
        Some(w) => (true, Some(w.range)),
        None => (false, p.lines),
    };
    let Some(r) = r else { return whole };
    whole.hunks.retain(|h| {
        let (s, n) = if old_side { (h.old_start, h.old_lines) } else { (h.new_start, h.new_lines) };
        s <= r[1] as i64 && s + n.max(1) > r[0] as i64
    });
    whole
}

/// A symbol's hunks only (no file headers: a part of a file is no patch to apply).
fn symbol_hunks(d: &FileDiff) -> String {
    let mut out = String::new();
    for h in &d.hunks {
        out.push_str(&hunk_header(h, None));
        out.push('\n');
        for l in &h.lines {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

/// The text output: a line about what changes it, then one section per peer: its plain name and state, then the diff
/// (or --stat, --name-only); for a peer whose copy is the integration branch's, that it is, in words.
fn format_sections(r: &UncommittedRead, sections: &[(&PeerVersion, String, Option<FileDiff>)], mode: &str, now: i64, name_of: &dyn Fn(&PeerWork) -> String, verbose: bool, from: Option<&str>) -> String {
    let what = if r.kind == "path" { r.path.clone().unwrap_or_default() } else { r.target.clone() };
    if sections.is_empty() {
        return match from {
            Some(f) => format!("{f} is not changing {what}.\n"),
            None => format!("No other work is changing {what}.\n"),
        };
    }
    let changing = |d: &Option<FileDiff>| d.as_ref().is_some_and(|d| !format_file_diff(d).is_empty());
    let n = sections.iter().filter(|s| s.0.changed_lines.is_some() || changing(&s.2)).map(|s| s.0.work.workspace.id.as_str()).collect::<std::collections::HashSet<_>>().len();
    let against = sections.iter().find(|s| changing(&s.2)).map(|s| s.1.clone());
    let vs = match &against {
        Some(a) if a == "your workspace" => " Diffs against your workspace.".to_string(),
        Some(a) => format!(" Diffs against {a}."),
        None => String::new(),
    };
    let head = match n {
        0 => format!("{what}: no other work has a change to it that is not landed."),
        1 => format!("{what}: 1 other work changes it, not landed yet.{vs}"),
        n => format!("{what}: {n} other works change it, not landed yet.{vs}"),
    };
    let mut lines = vec![head];
    for (p, against, d) in sections {
        lines.push(String::new());
        let id = if verbose { p.work.txn_id.map(|t| format!(" [txn #{t}; {}]", p.work.who)).unwrap_or_default() } else { String::new() };
        lines.push(format!("{}{id}: {}", name_of(&p.work), facts(p, now).join("; ")));
        if p.private {
            // Another user's work: by name only (warn.other_users).
            lines.push(format!("{}: {}", p.path, mascc_stig_live::privacy::NAMES_ONLY));
            continue;
        }
        if let Some(l) = &p.changed_lines {
            // A work with no directory: what its host reported, not its text.
            let ranges = l.iter().map(|[a, b]| if a == b { format!("{a}") } else { format!("{a}–{b}") }).collect::<Vec<_>>().join(", ");
            let what = if l.is_empty() { "the whole file".to_string() } else { format!("line{} {ranges}", if l.len() == 1 && l[0][0] == l[0][1] { "" } else { "s" }) };
            lines.push(format!("{}: they changed {what}; its text is in their host's sandbox, so mascc knows only the lines and blob ids", p.path));
            continue;
        }
        let text = d.as_ref().map(format_file_diff).unwrap_or_default();
        if text.is_empty() {
            lines.push(if d.is_some() && against == "your workspace" {
                format!("(no difference from {against})")
            } else {
                let copy = match &p.symbol {
                    Some(s) => format!("{}:{s}", p.path),
                    None => p.path.clone(),
                };
                format!("their copy of {copy} equals {against}: nothing to account for")
            });
            continue;
        }
        let Some(d) = d else { continue };
        if let Some(s) = &p.symbol {
            let renamed = p.renamed_from.as_ref().map(|r| format!(", renamed from {r}")).unwrap_or_default();
            let where_ = match p.lines {
                Some([a, b]) if p.text.is_some() => format!("{}, lines {a}–{b} in their copy{renamed}", p.path),
                _ if p.text.is_none() => format!("{}, removed", p.path),
                _ => format!("{}{renamed}", p.path),
            };
            let n = d.hunks.len();
            lines.push(format!("{s} ({where_}): {}", if n == 1 { "1 hunk".to_string() } else { format!("{n} hunks") }));
        }
        match mode {
            "name-only" => lines.push(d.path.clone()),
            "stat" => lines.push({
                let s = format_stat(std::slice::from_ref(d), 60);
                s.strip_suffix('\n').unwrap_or(&s).to_string()
            }),
            _ if p.symbol.is_some() => {
                let h = symbol_hunks(d);
                lines.push(h.strip_suffix('\n').unwrap_or(&h).to_string())
            }
            _ => lines.push(text.strip_suffix('\n').unwrap_or(&text).to_string()),
        }
    }
    format!("{}\n", lines.join("\n"))
}
