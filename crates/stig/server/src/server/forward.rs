//! The coordinator's side of the forwarding process (spec/grpc.md "The forwarding process"): `Forward` applies a
//! clone's hook events in order, each once; `News` gives the warnings waiting for its sessions, not taken.

use super::*;
use mascc_proto::v1 as pb;

/// The clone a forwarded call names: a workspace of kind clone the store knows.
fn clone_of(sh: &Shared, id: &str) -> Result<mascc_stig_core::Workspace, WireError> {
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    let row = db.find_workspace(id)?.ok_or_else(|| err("not-a-workspace", format!("no workspace {id} in this repository's store (register it first: mascc workspace join)")))?;
    if !mascc_stig_core::workspace::is_clone_kind(&row.workspace.kind) {
        return Err(err("not-a-workspace", format!("the workspace {id} is of kind {}: only a clone forwards its events", row.workspace.kind)));
    }
    Ok(row.workspace)
}

/// The capture a forwarded event carries (`{"preState": …}` or `{"accesses": […]}`).
#[allow(clippy::type_complexity)]
fn capture_of(
    text: &str,
) -> Result<(Option<mascc_stig_core::types::PreState>, Option<Vec<mascc_stig_core::types::AccessRecord>>, Option<String>, Option<mascc_stig_hooks::hook::ReportedSync>, Option<serde_json::Value>), WireError> {
    if text.trim().is_empty() {
        return Ok((None, None, None, None, None));
    }
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| invalid(format!("`capture` is not JSON: {e}")))?;
    let pre = match v.get("preState") {
        None | Some(serde_json::Value::Null) => None,
        Some(p) => Some(serde_json::from_value(p.clone()).map_err(|e| invalid(format!("`capture.preState`: {e}")))?),
    };
    let accesses = match v.get("accesses") {
        None | Some(serde_json::Value::Null) => None,
        Some(a) => Some(serde_json::from_value(a.clone()).map_err(|e| invalid(format!("`capture.accesses`: {e}")))?),
    };
    let denied = v.get("denied").and_then(serde_json::Value::as_str).map(str::to_string);
    let sync = match v.get("sync") {
        None | Some(serde_json::Value::Null) => None,
        Some(x) => Some(mascc_stig_hooks::hook::ReportedSync::from_json(x).ok_or_else(|| invalid("`capture.sync`: not a sync's outcome"))?),
    };
    let shown_sizes = v.get("shownSizes").filter(|x| x.is_object()).cloned();
    Ok((pre, accesses, denied, sync, shown_sizes))
}

/// Apply a clone's events in order: an event at or below the highest applied is a duplicate and skipped; an event
/// after a gap ends the call (the client sends again from the first one missing). Each is applied as its hook would
/// have recorded it, after its published state is taken in.
pub(super) fn forward(sh: &Shared, r: pb::ForwardRequest) -> Result<pb::ForwardResponse, WireError> {
    let ws = clone_of(sh, &r.workspace_id)?;
    let mut events = r.events;
    events.sort_by_key(|e| e.seq);
    let mut texts = Vec::new();
    // Hook events run one at a time, exclusively of the SDK's observe path (the parsers switch).
    let _g = sh.engine.write().unwrap_or_else(|p| p.into_inner());
    let mut applied = sh.store.lock().unwrap_or_else(|p| p.into_inner()).forward_seq(&ws.id)?;
    let before = mascc_stig_git::clone::wip::published_oid(&ws);
    let mut taken_in: Option<String> = None;
    let take = |oid: &str, taken_in: &mut Option<String>| {
        if taken_in.as_deref() != Some(oid) && mascc_stig_git::clone::wip::published_oid(&ws).as_deref() != Some(oid) && !mascc_stig_git::clone::wip::take_in(&ws, oid) {
            mascc_stig_core::home::log_error(Some(&sh.ctx.data_dir), &format!("taking in the state {oid} of {} from the shared remote failed: its last state is read", ws.id));
        }
        *taken_in = Some(oid.to_string());
    };
    for e in events {
        if e.seq <= applied {
            continue;
        }
        if e.seq != applied + 1 {
            break;
        }
        if let Some(oid) = e.published.as_deref().filter(|o| !o.is_empty()) {
            take(oid, &mut taken_in);
        }
        let (pre_state, accesses, denied, sync, shown_sizes) = capture_of(&e.capture)?;
        let f = mascc_stig_hooks::hook::Forwarded {
            seq: e.seq,
            args: e.args,
            input: e.input,
            head: e.head,
            branch: e.branch,
            pre_state,
            accesses,
            denied,
            sync,
            shown: e.shown,
            shown_keys: vec![],
            shown_sizes,
            label: e.agent_label,
            task: e.task,
            at: None,
        };
        let (ctx, ws2) = (sh.ctx.clone(), ws.clone());
        let out = std::thread::Builder::new()
            .name("mascc-serve-forward".into())
            .stack_size(HOOK_STACK)
            .spawn(move || -> Result<mascc_stig_hooks::hook::Applied, String> {
                let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).map_err(|e| e.to_string())?;
                mascc_stig_hooks::hook::apply_forwarded(&ctx, &db, &ws2, &f)
            })
            .map_err(internal)?
            .join()
            .map_err(|_| internal("a forwarded event panicked"))?
            .map_err(internal)?;
        applied = e.seq;
        sh.hooks_served.fetch_add(1, Ordering::Relaxed);
        if let (Some(session), Some(text)) = (out.session, out.text) {
            texts.push(pb::SessionText { session, text });
        }
    }
    if let Some(oid) = r.published.as_deref().filter(|o| !o.is_empty()) {
        take(oid, &mut taken_in);
    }
    drop(_g);
    check_if_head_moved(sh, before.as_deref(), taken_in.as_deref());
    let news = news(sh, &ws.id)?;
    Ok(pb::ForwardResponse { header: Some(pb::ResponseHeader { revision: sh.revision() }), applied, texts, news: Some(news) })
}

/// The warnings waiting for each open session of a clone, one delivery's worth each, not taken.
pub(super) fn news(sh: &Shared, id: &str) -> Result<pb::NewsResponse, WireError> {
    let ws = clone_of(sh, id)?;
    let ctx = sh.ctx.clone();
    let db = SqliteStore::open(&ctx.db_path, StoreOptions::default())?;
    let policy = mascc_stig_core::policy::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::policy::default_policy());
    let now = mascc_stig_core::clock::now_ms();
    let sessions: Vec<String> = {
        let mut st = db.conn().prepare("SELECT id FROM session WHERE workspace_id = ? AND ended_at IS NULL ORDER BY id").map_err(internal)?;
        let rows = st.query_map([&ws.id], |r| r.get::<_, String>(0)).map_err(internal)?;
        rows.filter_map(Result::ok).collect()
    };
    let mut roots: Vec<String> = Vec::new();
    for s in sessions {
        let root = mascc_stig_live::live::root_of(&db, &s)?;
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let mut out = Vec::new();
    let _g = sh.engine.read().unwrap_or_else(|p| p.into_inner());
    for root in roots {
        let w = mascc_stig_live::txn::Work::attach(&db, &ctx, &ws, &root, None);
        let pending = db.with_tx(|_| w.pending(&policy, now))?;
        let Some((take, more)) = pending else { continue };
        // Each warning as the agent reads it: its line, its envelope (made now) and its hunks.
        let lines = mascc_stig_live::txn::render_rows(&db, &ctx, &policy, &take, now)?;
        let items = take.iter().zip(lines).map(|(n, (_, line))| pb::NewsItem { notification: n.id, line, severity: n.severity.clone() }).collect();
        out.push(pb::SessionNews { session: root, items, more: more as i64 });
    }
    let applied = db.forward_seq(&ws.id)?;
    let locks = mascc_stig_live::live::locks_against(&db, &policy, &ws.id, now)?
        .into_iter()
        .map(|(path, d)| pb::WriteLock { path, decision: d.decision.into(), reason: d.reason })
        .collect();
    let sync = db
        .get_meta(&format!("{}{}", mascc_stig_hooks::hook::META_SYNC_ELSEWHERE, ws.id))?
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            let txn = v.get("txn")?.as_i64()?;
            let s = |k: &str| v.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
            Some(pb::SyncDue { txn, target: s("target")?, tip: s("tip")?, head: s("head") })
        })
        .filter(|s| db.get_txn(s.txn).ok().flatten().is_some_and(|t| t.status == "open"));
    Ok(pb::NewsResponse { header: Some(pb::ResponseHeader { revision: sh.revision() }), sessions: out, applied, locks, lock_rules: lock_rules(&policy), sync })
}

/// The rules that lock paths, for a clone's hook (`NewsResponse.lock_rules`); empty when none does.
fn lock_rules(policy: &mascc_stig_core::Policy) -> String {
    if !mascc_stig_live::live::locks_any(policy) {
        return String::new();
    }
    let rules: Vec<serde_json::Value> = policy
        .path_rules
        .iter()
        .map(|r| {
            let mut m = serde_json::json!({ "paths": r.paths });
            if let Some(a) = r.on_conflict {
                m["on_conflict"] = serde_json::json!(a);
            }
            m
        })
        .collect();
    serde_json::json!({ "default_action": policy.default_action, "path_rules": rules, "unreachable": policy.lease_unreachable }).to_string()
}

/// A clone publishes its state from content it sends (spec/grpc.md "Publishing without the mascc binary"): the
/// coordinator makes its work-in-progress commit and pushes it to the shared remote.
pub(super) fn publish(sh: &Shared, r: pb::PublishRequest) -> Result<pb::PublishResponse, WireError> {
    let ws = clone_of(sh, &r.workspace_id)?;
    let target = sh.store.lock().unwrap_or_else(|p| p.into_inner()).get_workspace(&ws.id)?.and_then(|w| w.target);
    let sent = mascc_stig_git::clone::wip::SentState {
        head: r.head,
        branch: r.branch,
        bundle: r.bundle,
        files: r.files.into_iter().map(|f| mascc_stig_git::clone::wip::SentFile { path: f.path, content: f.content, executable: f.executable }).collect(),
        merging: r.merging,
        rebasing: r.rebasing,
        busy: r.busy,
        reflog: r.reflog,
    };
    // One publish of a workspace at a time, and none while its events are applied.
    let _g = sh.engine.write().unwrap_or_else(|p| p.into_inner());
    let before = mascc_stig_git::clone::wip::published_oid(&ws);
    let published = mascc_stig_git::clone::wip::publish_sent(&ws, target.as_deref(), &sent).map_err(invalid)?;
    drop(_g);
    check_if_head_moved(sh, before.as_deref(), Some(&published));
    Ok(pb::PublishResponse { header: Some(pb::ResponseHeader { revision: sh.revision() }), published })
}

/// A clone on another machine has no store, so its git hooks can't check (spec/hooks.md): they publish, and here,
/// when the state taken in says its HEAD moved (a commit, merge or rebase there; the commit's parent is the clone's
/// HEAD), the coordinator runs the check a worktree's git hook runs, `check --all --warn --quiet --coalesce`, from its
/// checkout: coalesced with every other one of the target, so a burst of commits is still one check at a time.
fn check_if_head_moved(sh: &Shared, before: Option<&str>, after: Option<&str>) {
    // A first state (a clone that just joined) moved nothing.
    let (Some(before), Some(after)) = (before, after) else { return };
    if before == after {
        return;
    }
    let root = &sh.ctx.repo.workspace_root;
    // Only where `mascc setup` installed the git hooks: a worktree's commit runs none otherwise.
    let hd = mascc_stig_git::githooks::hooks_dir(root, &sh.ctx.repo.common_dir);
    if !mascc_stig_git::githooks::has_git_hooks(&hd.dir) {
        return;
    }
    let head = |oid: &str| mascc_stig_git::git_maybe(root, &["rev-parse", "--verify", "--quiet", &format!("{oid}^1")]).map(|h| h.trim().to_string());
    let now = head(after);
    if now.is_none() || head(before) == now {
        return;
    }
    let Some(exe) = mascc_stig_git::clone::background::program() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["check", "--all", "--warn", "--quiet", "--coalesce"])
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    match mascc_stig_git::child::stdio_only(&mut cmd).spawn() {
        // Reaped off the call: a check runs for seconds, a coalesced one that finds another running ends at once.
        Ok(mut c) => {
            let _ = std::thread::Builder::new().name("mascc-serve-git-check".into()).spawn(move || c.wait());
        }
        Err(e) => mascc_stig_core::home::log_error(Some(&sh.ctx.data_dir), &format!("mascc serve: starting the check after a clone's HEAD moved: {e}")),
    }
}
