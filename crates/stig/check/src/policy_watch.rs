//! The repository's policy changing while mascc runs (docs/configuration.md "Changing the policy while mascc runs";
//! spec/grpc.md `ReloadPolicy`, "Events" `policy`).
//!
//! Every call reads the policy files when it runs (nothing caches a policy between calls), so a changed file applies
//! from the next call on. What this module adds: noticing a change, so that it can be told. `mascc serve` checks the
//! two files (the repository's `.mascc/policy.json` in the main checkout, and the local policy) at each tick by
//! their modification time, size and inode, and reads them only when one of these moved; `ReloadPolicy` (`mascc policy
//! reload`, the SDKs' `reloadPolicy()`) reads them at once. A change is recorded as a `lifecycle` row
//! (`PolicyChanged`, no session) with what changed: the `policy` event of the stream, and the history that tells
//! which isolation level and which `signals.events` were in force at a revision.
//!
//! What changes at once and what only for new work: the isolation level (`isolation`, and `landing.reads` when it
//! follows the level) applies to work that begins after the change; work already open lands at the level it began
//! under. The workspaces' place and branch names (`workspaces.root`, `workspaces.branch_prefix`,
//! `workspaces.kinds`) apply to workspaces made after it. Everything else applies at once, to work in progress too:
//! `signals.*` (delivery levels, the sync digest, who sees what on the event stream), `warn.*`, `automation.*`,
//! `landing.*`, the path rules and leases, `branches.*`.

use std::borrow::Cow;

use mascc_stig_core::policy::{local_policy_path, repo_policy_path, Policy};
use mascc_stig_core::TxnRow;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

use crate::RepoContext;

/// The `lifecycle` event of a policy change.
pub const EVENT: &str = "PolicyChanged";

/// The store's record of the effective policy last seen (its [`snapshot`]), and of the last error seen.
const META: &str = "policy.effective";
const META_ERROR: &str = "policy.error";

/// The keys (two levels deep) that apply to new work only; every other key applies at once.
const NEW_WORK: &[&str] = &["isolation", "workspaces.root", "workspaces.branch_prefix", "workspaces.kinds"];

/// The checkout whose `.mascc/policy.json` is the repository's: the main checkout (else, in a bare repository, the
/// workspace of the context), whichever workspace the process runs in.
fn root(ctx: &RepoContext) -> std::path::PathBuf {
    mascc_stig_git::gitinfo::main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone())
}

/// The repository's effective policy: the main checkout's `.mascc/policy.json` and the local policy.
pub fn effective(ctx: &RepoContext) -> Result<Policy, String> {
    mascc_stig_core::load_policy(Some(&root(ctx)), &ctx.repo.common_dir).map_err(|e| e.to_string())
}

/// The two policy files' modification time (ns), size and identity (None: no file).
pub type Stamp = Vec<Option<(i128, u64, mascc_stig_core::fsid::FileId)>>;

/// The policy files' [`Stamp`]: what the server compares at each tick.
pub fn stamp(ctx: &RepoContext) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    [repo_policy_path(&root(ctx)), local_policy_path(&ctx.repo.common_dir)]
        .iter()
        .map(|f| std::fs::metadata(f).ok().map(|m| (i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()), m.len(), mascc_stig_core::fsid::of(f, &m))))
        .collect()
}

/// What is compared and diffed of a policy: its JSON form without what is derived or descriptive (the resolved rules,
/// which follow the isolation level and the policy's own `rules` entries; the sources; the keys a profile set), with
/// the policy's own `rules` entries as `rules`.
fn snapshot(p: &Policy) -> Value {
    let mut j = p.to_json();
    if let Value::Object(o) = &mut j {
        for k in ["source", "from_profile", "rules"] {
            o.remove(k);
        }
        let own = o.remove("rule_overrides").unwrap_or(Value::Null);
        o.insert("rules".into(), own);
    }
    j
}

/// The settings the history keeps at each change: the isolation level and who sees what.
fn state(p: &Value) -> Value {
    let s = &p["signals"];
    json!({ "isolation": p["isolation"], "events": s["events"], "observers": s["observers"], "other_users": p["warn"]["other_users"], "profile": p["profile"] })
}

/// The keys (two levels deep) whose value differs, in the policy's order, with their values before and after.
fn diff(before: &Value, after: &Value) -> Vec<(String, Value, Value)> {
    let empty = Map::new();
    let (b, a) = (before.as_object().unwrap_or(&empty), after.as_object().unwrap_or(&empty));
    let mut keys: Vec<&String> = a.keys().collect();
    keys.extend(b.keys().filter(|k| !a.contains_key(*k)));
    let mut out = vec![];
    for k in keys {
        let (x, y) = (b.get(k).unwrap_or(&Value::Null), a.get(k).unwrap_or(&Value::Null));
        if x == y {
            continue;
        }
        match (x.as_object(), y.as_object()) {
            (Some(xo), Some(yo)) if k != "rules" => {
                let mut sub: Vec<&String> = yo.keys().collect();
                sub.extend(xo.keys().filter(|s| !yo.contains_key(*s)));
                for s in sub {
                    let (u, v) = (xo.get(s).unwrap_or(&Value::Null), yo.get(s).unwrap_or(&Value::Null));
                    if u != v {
                        out.push((format!("{k}.{s}"), u.clone(), v.clone()));
                    }
                }
            }
            _ => out.push((k.clone(), x.clone(), y.clone())),
        }
    }
    out
}

/// Does a changed key apply to new work only? `landing.reads` does when it follows the isolation level, which changed.
fn new_work_only(key: &str, keys: &[(String, Value, Value)], after: &Value) -> bool {
    NEW_WORK.contains(&key) || (key == "landing.reads" && after["landing"]["reads_source"] == "preset" && keys.iter().any(|(k, _, _)| k == "isolation"))
}

/// A value for a sentence: a string as it is, anything else as JSON.
fn shown(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "unset".into(),
        v => v.to_string(),
    }
}

/// The change's sentence (the event's `summary`, what `mascc policy reload` prints).
fn sentence(keys: &[(String, Value, Value)], at_once: &[String], new_work: &[String]) -> String {
    let profile = keys.iter().find(|(k, _, _)| k == "profile").map(|(_, b, a)| format!(" from the {} profile to the {} profile", shown(b), shown(a))).unwrap_or_default();
    let mut s = format!("The policy changed{profile}.");
    let isolation = keys.iter().find(|(k, _, _)| k == "isolation");
    if !at_once.is_empty() {
        s.push_str(&format!(" At once, for work in progress too: {}.", at_once.join(", ")));
    }
    if !new_work.is_empty() {
        let level = isolation.map(|(_, b, a)| format!(" (open work keeps {}; work that begins from now on is {})", shown(b), shown(a))).unwrap_or_default();
        s.push_str(&format!(" For new work only: {}{level}.", new_work.join(", ")));
    }
    s
}

/// What a check found.
#[derive(Debug, Clone)]
pub struct Reload {
    /// The change it recorded (the `policy` event's fields), if the policy changed since the last one recorded.
    pub change: Option<Value>,
    /// The effective policy now, or why it doesn't load (calls then use the defaults, or fail with `policy`).
    pub policy: Result<Policy, String>,
}

/// Read the policy files and compare the effective policy with the last one recorded: a difference (or a new error)
/// is recorded as a [`EVENT`] row and returned. `by` says who looked: `watch` (the server's tick) or `reload` (an
/// explicit call). The first check of a store only records what it found (there is nothing to compare with).
pub fn check(db: &SqliteStore, ctx: &RepoContext, by: &str) -> StoreResult<Reload> {
    let policy = effective(ctx);
    let now = mascc_stig_core::clock::now_ms();
    let change = db.with_tx(|db| {
        let last = db.get_meta(META)?.and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let p = match &policy {
            Err(e) => {
                if db.get_meta(META_ERROR)?.as_deref() == Some(e.as_str()) {
                    return Ok(None);
                }
                db.set_meta(META_ERROR, Some(e))?;
                let detail = json!({
                    "by": by, "error": e, "changed": [], "atOnce": [], "newWork": [],
                    "summary": format!("The policy doesn't load, so mascc uses its defaults until it is fixed (a landing fails): {e}"),
                });
                db.insert_lifecycle(None, EVENT, now, Some(&detail))?;
                return Ok(Some(detail));
            }
            Ok(p) => p,
        };
        let had_error = db.get_meta(META_ERROR)?.is_some();
        if had_error {
            db.set_meta(META_ERROR, None)?;
        }
        let snap = snapshot(p);
        let Some(last) = last else {
            db.set_meta(META, Some(&snap.to_string()))?;
            return Ok(None);
        };
        if last == snap && !had_error {
            return Ok(None);
        }
        let keys = diff(&last, &snap);
        db.set_meta(META, Some(&snap.to_string()))?;
        if keys.is_empty() && !had_error {
            return Ok(None);
        }
        let (mut at_once, mut new_work) = (vec![], vec![]);
        for (k, _, _) in &keys {
            if new_work_only(k, &keys, &snap) {
                new_work.push(k.clone());
            } else {
                at_once.push(k.clone());
            }
        }
        let summary = if keys.is_empty() { "The policy loads again; nothing in it changed.".to_string() } else { sentence(&keys, &at_once, &new_work) };
        let detail = json!({
            "by": by,
            "profile": snap["profile"],
            "changed": keys.iter().map(|(k, _, _)| k.clone()).collect::<Vec<_>>(),
            "atOnce": at_once,
            "newWork": new_work,
            "before": Value::Object(keys.iter().map(|(k, b, _)| (k.clone(), b.clone())).collect()),
            "after": Value::Object(keys.iter().map(|(k, _, a)| (k.clone(), a.clone())).collect()),
            "prior": state(&last),
            "state": state(&snap),
            "source": p.source,
            "summary": summary,
        });
        db.insert_lifecycle(None, EVENT, now, Some(&detail))?;
        Ok(Some(detail))
    })?;
    Ok(Reload { change, policy })
}

/// The settings in force at each revision, as the recorded changes tell them.
#[derive(Debug, Clone, Default)]
pub struct History {
    /// (revision, before, after) of each change, in order.
    changes: Vec<(i64, Value, Value)>,
}

impl History {
    pub fn load(db: &SqliteStore) -> StoreResult<History> {
        let mut st = db.conn().prepare_cached("SELECT rev, detail_json FROM lifecycle WHERE event = ?1 AND rev IS NOT NULL AND session_id IS NULL ORDER BY rev, id")?;
        let rows = st.query_map([EVENT], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))?;
        let mut changes = vec![];
        for r in rows {
            let (rev, d) = r?;
            let Some(d) = d.and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
            if d["state"].is_object() && d["prior"].is_object() {
                changes.push((rev, d["prior"].clone(), d["state"].clone()));
            }
        }
        Ok(History { changes })
    }

    /// The settings in force at revision `rev` (the history's [`state`]: isolation, events, observers, other_users,
    /// profile); None after the last recorded change, or without one: then the policy files say.
    pub fn at(&self, rev: i64) -> Option<&Value> {
        let i = self.changes.iter().position(|(r, _, _)| *r > rev)?;
        Some(if i == 0 { &self.changes[0].1 } else { &self.changes[i - 1].2 })
    }
}

/// The policy a work lands under: `policy`, at the isolation level in force when the work began if the level changed
/// since.
pub fn for_work<'a>(db: &SqliteStore, txn: &TxnRow, policy: &'a Policy) -> StoreResult<Cow<'a, Policy>> {
    let Some(began) = txn.began_rev else { return Ok(Cow::Borrowed(policy)) };
    let history = History::load(db)?;
    match history.at(began).and_then(|s| s["isolation"].as_str()) {
        Some(level) if level != policy.isolation => Ok(Cow::Owned(policy.at_isolation(level))),
        _ => Ok(Cow::Borrowed(policy)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_is_two_levels_deep_and_rules_are_one_key() {
        let a = json!({ "profile": "isolation", "signals": { "events": "owners", "budget": 3 }, "rules": { "x": 1 }, "isolation": "serializable" });
        let b = json!({ "profile": "awareness", "signals": { "events": "all", "budget": 3 }, "rules": { "x": 2 }, "isolation": "snapshot" });
        let d = diff(&a, &b);
        let keys: Vec<&str> = d.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(keys, ["profile", "signals.events", "rules", "isolation"]);
        let at_once: Vec<&str> = keys.iter().copied().filter(|k| !new_work_only(k, &d, &b)).collect();
        assert_eq!(at_once, ["profile", "signals.events", "rules"]);
    }

    #[test]
    fn the_history_says_what_was_in_force_at_a_revision() {
        let h = History {
            changes: vec![(10, json!({ "isolation": "serializable" }), json!({ "isolation": "snapshot" })), (20, json!({ "isolation": "snapshot" }), json!({ "isolation": "read-committed" }))],
        };
        assert_eq!(h.at(3).unwrap()["isolation"], "serializable");
        assert_eq!(h.at(10).unwrap()["isolation"], "snapshot");
        assert_eq!(h.at(19).unwrap()["isolation"], "snapshot");
        assert!(h.at(20).is_none(), "after the last change: the files say");
        assert!(History::default().at(1).is_none());
    }

    /// Work keeps the isolation level it began under; work that begins after the change has the new one.
    #[test]
    fn work_lands_at_the_isolation_level_it_began_under() {
        let dir = tempfile::tempdir().unwrap();
        let db = SqliteStore::open(&dir.path().join("mascc.db"), mascc_stig_store::StoreOptions::default()).unwrap();
        let ws = |l: &str| mascc_stig_core::Workspace { id: format!("ws-{l}"), repository: "r".into(), kind: "git-worktree".into(), machine: "local".into(), locator: l.into() };
        let before = db.with_tx(|d| d.open_txn_for(&ws("/a"), Some("a"), None, 1, None)).unwrap();
        let change = json!({ "prior": { "isolation": "serializable" }, "state": { "isolation": "snapshot" } });
        db.with_tx(|d| d.insert_lifecycle(None, EVENT, 2, Some(&change))).unwrap();
        let after = db.with_tx(|d| d.open_txn_for(&ws("/b"), Some("b"), None, 3, None)).unwrap();
        let now = mascc_stig_core::default_policy().at_isolation("snapshot"); // the files say snapshot now
        let old = db.get_txn(before).unwrap().unwrap();
        let new = db.get_txn(after).unwrap().unwrap();
        assert_eq!(for_work(&db, &old, &now).unwrap().isolation, "serializable");
        assert_eq!(for_work(&db, &new, &now).unwrap().isolation, "snapshot");
        assert!(matches!(for_work(&db, &new, &now).unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn a_policy_at_another_isolation_level() {
        let p = mascc_stig_core::default_policy();
        let q = p.at_isolation("read-committed");
        assert_eq!(q.isolation, "read-committed");
        assert_ne!(q.rules, p.rules);
        assert_eq!(q.at_isolation("serializable"), p);
        assert_eq!(p.at_isolation("nonsense"), p);
    }
}
