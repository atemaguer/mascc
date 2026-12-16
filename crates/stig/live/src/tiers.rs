//! The tiers of delivery (spec/hooks.md "Warning delivery"; the policy's `signals.tier`): every queued warning is in
//! one tier class ([`mascc_stig_core::policy::TIER_CLASSES`]), and the class decides when the agent hears of it:
//!
//! - **interrupt**, at the agent's next tool call: two works wrote the same lines or file (`ww`), a change breaks code
//!   the work calls or the work's change breaks another's (`breaks`), another open work defines the same new names in
//!   the same file before either landed (`duplicate_same_file`), and the exceptions: main changed lines this work
//!   changed (`landed_over`), the landing check found what would reject the work's landing now (`cannot_land`), a
//!   changed signature or a removed name the work's code uses (`uses`), mascc's sync
//!   conflicts or failed (`sync_conflict`), a rejected landing told to an agent that lands (`landing_rejected`);
//! - **digest**, at a natural break (a commit, a passing test run, the end of a turn, or `mascc status --warnings`):
//!   stale reads, sync notices, "another agent is in this checkout" after the first time, the other duplicates
//!   (`duplicate`), the other findings;
//! - **record** (`silent`: status, the landing check and the event stream only): reads of another workspace by
//!   themselves, notices for another role, and anything moot when it would be delivered (the other work was aborted,
//!   or landed under a read; the agent re-read the file where it can see the change; the other work's copy of the file
//!   is its integration branch's, so it has no change there).
//!
//! The classes are those the calibration on recorded warnings found:
//! a pressure score over these signals reduced to them. [`class_of`] and [`moot_of`] are pure, so that the
//! calibration's replay (mascc-bench `pressure_replay tiers`) runs this code on recorded stores; [`facts`] reads what
//! they need from the store.

use mascc_stig_core::policy::TIER_EXCEPTIONS;
pub use mascc_stig_store::lease::Liveness;
use mascc_stig_core::{NotificationRow, Policy};
use mascc_stig_store::{rusqlite::params, SqliteStore, Store, StoreResult};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// What a warning's tier depends on besides the warning itself, from the store ([`facts`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    /// The recipient lands its own work: its harness doesn't (`automation.lander` is not `harness`), and it ran
    /// `mascc land` itself, or no other session of the repository did (no coordinator lands for it).
    pub lands: bool,
    /// The recipient was told before that another agent is in its checkout.
    pub shared_told: bool,
    /// The source work's status (`open`, `committed`, `aborted`), if the warning has one.
    pub source_status: Option<String>,
    /// The source work is in the recipient's checkout.
    pub same_checkout: bool,
    /// The recipient read the warning's file after the warning was queued.
    pub reread: bool,
    /// A live warning about the source work's change to the file (`ww`, `stale_read`): the source work is open and its
    /// copy of the file is now byte for byte its integration branch's (it undid its change, or the branch has it too).
    pub no_change: bool,
    /// The source work's liveness (spec/store.md §5.4), when it is open: idle or dormant when nothing was heard of it
    /// for `warn.idle_after` or `warn.dormant_after`. None: not known (a replay), or no source work.
    pub liveness: Option<Liveness>,
    /// A stale read whose reader's newest access of the file came more than `warn.reads_fade_after` before the warning
    /// was queued: the read is old news for the reader (spec/policy.md "Moot").
    pub faded: bool,
}

/// The tier of one queued warning: its class and, when moot, why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tier {
    pub class: &'static str,
    pub moot: Option<&'static str>,
}

impl Tier {
    /// The class its level is looked up by: `moot` when it is moot.
    pub fn effective(&self) -> &'static str {
        if self.moot.is_some() {
            "moot"
        } else {
            self.class
        }
    }
}

/// Is a tier class an exception (it interrupts past the ceiling, `signals.budget`)?
pub fn is_exception(class: &str) -> bool {
    TIER_EXCEPTIONS.contains(&class)
}

fn detail(n: &NotificationRow) -> Value {
    n.detail_json.as_deref().and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null)
}

/// Kinds about the agent's own work: never moot by another work's fate.
/// Arrival notes (crate::arrival) name several works, none of them its source: never moot either.
const OWN_KINDS: &[&str] = &["refresh", "checkpoint", "landing", "subscription", "arrival"];

/// Refresh outcomes that mean the sync could not bring the target in.
const SYNC_FAILED: &[&str] = &["not_clean", "git_failed", "unkept", "workspace_broken"];

/// The classes a warning about an idle work leaves for `idle` (spec/policy.md "Tiers"): what another work's change
/// means for this one. Not the exceptions about the target or a landing (`landed_over`, `cannot_land`), nor the notices
/// about this work or a shared checkout.
const IDLE_DEMOTES: &[&str] = &["ww", "breaks", "uses", "stale_read", "phantom", "duplicate", "duplicate_same_file", "other"];

/// Is the warning about what the source work changed (not about its fate: an abort, an expiry), so that the source
/// work's liveness decides how it is told?
fn about_source_change(n: &NotificationRow, d: &Value) -> bool {
    !OWN_KINDS.contains(&n.kind.as_str()) && d.get("aborted").is_none() && d.get("expired").is_none()
}

/// The tier class of a queued warning: `idle` when the work it is about is idle and the warning is about its change
/// ([`IDLE_DEMOTES`]); else its own.
pub fn class_of(n: &NotificationRow, f: &Facts) -> &'static str {
    let class = own_class(n, f);
    let idle = matches!(f.liveness, Some(Liveness::Idle { .. } | Liveness::Dormant { .. }));
    if idle && IDLE_DEMOTES.contains(&class) && about_source_change(n, &detail(n)) {
        return "idle";
    }
    class
}

/// The tier class of a queued warning by what it says, whatever the liveness of its source.
fn own_class(n: &NotificationRow, f: &Facts) -> &'static str {
    let d = detail(n);
    let msg = n.message.as_str();
    let blocks = d.get("level").and_then(Value::as_str) == Some("error");
    match n.kind.as_str() {
        "isolation_violation" if d.get("violation").and_then(Value::as_str) == Some("cross_workspace") => "cross_workspace",
        // A landed change over lines this work changed (the landing check's ww): it can't land as it is.
        "ww" if msg.contains("overlapping your change") => "landed_over",
        // The landing check's finding at level `error`: the work's landing would be rejected for it now.
        _ if blocks && n.kind != "isolation_violation" => "cannot_land",
        "ww" => "ww",
        "write_skew" | "read_version_mismatch" => "breaks",
        "stale_read" if uses(n, &d) => "uses",
        "stale_read" => "stale_read",
        "refresh" => {
            let what = d.get("refresh").and_then(Value::as_str).unwrap_or("");
            if SYNC_FAILED.contains(&what) {
                "sync_conflict"
            } else if msg.contains("Your code still uses the old version") || msg.contains("Your calls that still use the old version") {
                "uses"
            } else {
                "sync"
            }
        }
        "landing" if !f.lands => "other_role",
        "landing" => match d.get("result").and_then(Value::as_str) {
            Some("rejected" | "partial") => "landing_rejected",
            _ => "landing",
        },
        "isolation_violation" => match d.get("violation").and_then(Value::as_str) {
            Some("cross_workspace") => "cross_workspace",
            Some("shared_workspace") if f.shared_told => "shared_checkout",
            Some("shared_workspace") => "shared_checkout_first",
            _ => "other",
        },
        // Code the work wrote over another work's uncommitted symbol it was shown: that symbol changed again or was
        // dropped (a peek dependency, mascc-stig-live peek.rs).
        "dirty_read" if n.dedupe_key.starts_with("peek:") => "uses",
        // A work this one read uncommitted was aborted or expired (mascc-stig-store lease.rs): its code uses that version,
        // or it only read it.
        "dirty_read" if d.get("aborted").is_some() || d.get("expired").is_some() => {
            if d.get("uses").and_then(Value::as_array).is_some_and(|u| !u.is_empty()) {
                "uses"
            } else {
                "other"
            }
        }
        "phantom" => "phantom",
        "arrival" => "arrival",
        // Two open works define the same new names (or add the same new lines): in the same file and before either
        // landed, it is about to be a conflict.
        "duplicate" => {
            let landed = matches!(f.source_status.as_deref(), Some("committed" | "aborted"));
            if d.get("same_file").and_then(Value::as_bool) == Some(true) && !landed {
                "duplicate_same_file"
            } else {
                "duplicate"
            }
        }
        "subscription" => "subscription",
        "checkpoint" => "checkpoint",
        // Another branch: high when a line of the agent's uses a name it changed or removed (by parse).
        "branch" if n.severity == "high" => "uses",
        _ => "other",
    }
}

/// Does a stale read rest on a name the recipient's code uses, whose signature changed or which was removed? By
/// symbols (a parser read the file): the recipient calls it, and the change is one its callers depend on (its
/// signature, what it returns, its removal or rename: the change's `contract`). By
/// names: a line the recipient wrote refers to the name (`uses`), or its change removes a name the other's code
/// refers to (`removes`), in the same package and language, or where one of the two files is not code.
fn uses(n: &NotificationRow, d: &Value) -> bool {
    match d.get("precision").and_then(Value::as_str) {
        Some("symbol") => {
            let calls = matches!(d.get("reason").and_then(Value::as_str), Some("calls" | "both"));
            let breaking = d.get("changes").and_then(Value::as_array).into_iter().flatten().any(|c| {
                c.get("contract").and_then(Value::as_bool) == Some(true)
                    || c.get("status").and_then(Value::as_str) == Some("removed")
                    || c.get("facets").and_then(Value::as_array).is_some_and(|f| f.iter().any(|x| x.as_str() == Some("signature")))
            });
            calls && breaking
        }
        Some("names") => {
            let at = n.path.as_deref().unwrap_or("");
            d.get("why").and_then(Value::as_array).into_iter().flatten().any(|w| {
                matches!(w.get("how").and_then(Value::as_str), Some("uses" | "removes")) && (w.get("word").is_none_or(Value::is_null) || near(w.get("path").and_then(Value::as_str).unwrap_or(at), at))
            })
        }
        _ => n.message.contains("You call ") && (n.message.contains("signature") || n.message.contains("removed")),
    }
}

/// The package of a path in a repository of several (`crates/x`, `sdk/x`, `packages/x`, `apps/x`), else "".
fn package(p: &str) -> String {
    let parts: Vec<&str> = p.trim_start_matches("./").split('/').collect();
    match parts.as_slice() {
        [top @ ("crates" | "sdk" | "packages" | "apps"), name, _, ..] => format!("{top}/{name}"),
        _ => String::new(),
    }
}

/// A file's programming language, None for text that is not code (Markdown, YAML, JSON, TOML …).
fn code_lang(p: &str) -> Option<&'static str> {
    let ext = p.rsplit_once('.').map_or("", |(_, e)| e);
    Some(match ext {
        "ts" | "tsx" | "js" | "mjs" | "cjs" | "jsx" => "js",
        "py" | "pyi" => "py",
        "rs" => "rs",
        "go" => "go",
        "java" | "kt" => "jvm",
        "rb" => "rb",
        "c" | "h" | "cc" | "cpp" | "hpp" => "c",
        "cs" => "cs",
        "swift" => "swift",
        "php" => "php",
        _ => return None,
    })
}

/// A name in `a` can refer to one in `b`: both are code of the same language in the same package, or one of them is
/// not code (a link in Markdown, a key in YAML read by code). A word shared by a Rust crate and a TypeScript SDK, or by
/// two crates, is rarely a use: the calibration found those matches mostly noise.
pub fn near(a: &str, b: &str) -> bool {
    match (code_lang(a), code_lang(b)) {
        (Some(x), Some(y)) => x == y && package(a) == package(b),
        _ => true,
    }
}

/// Why a queued warning is moot now, if it is: the other work was aborted; a read-based warning made while the other
/// work was uncommitted, and that work landed since (its landing tells the agent anew: a sync, a landed stale read);
/// a stale read of a file the agent read again where it can see the change (the other work is in its checkout, or
/// landed); a live write-write or stale read about a file whose copy in the other work is its integration branch's
/// (the work has no change there: it undid it, or the branch has it too).
pub fn moot_of(n: &NotificationRow, class: &str, f: &Facts) -> Option<&'static str> {
    // About the agent's own work, or about a dependency's fate (a dropped dependency is about the abort).
    if OWN_KINDS.contains(&n.kind.as_str()) || n.dedupe_key.starts_with("peek:") {
        return None;
    }
    let d = detail(n);
    if d.get("aborted").is_some() || d.get("expired").is_some() {
        return None;
    }
    let status = f.source_status.as_deref();
    if status == Some("aborted") {
        return Some("aborted");
    }
    // Nothing was heard of the other work for `warn.dormant_after`: nobody is told about it until it is active again.
    if matches!(f.liveness, Some(Liveness::Dormant { .. })) && status == Some("open") {
        return Some("dormant");
    }
    let read_based = matches!(class, "stale_read" | "phantom") || n.kind == "dirty_read";
    let live = n.dedupe_key.starts_with("live:");
    if read_based && live && status == Some("committed") {
        return Some("landed");
    }
    if f.no_change {
        return Some("no change");
    }
    // What the work only read, read long before the change came: old news. A stale read its code depends on (`uses`)
    // or that would stop its landing (`cannot_land`) is in another class, and stays.
    if f.faded && (class == "stale_read" || (class == "idle" && own_class(n, f) == "stale_read")) && !rests_on_change(&n.message) {
        return Some("faded read");
    }
    let landed = n.dedupe_key.starts_with("landed:");
    if class == "stale_read" && f.reread && (f.same_checkout || status == Some("committed") || landed) {
        return Some("reread");
    }
    None
}

/// Does a stale read's text say the work's change uses what changed (the landing check's: `your change uses f, whose
/// body changed`; `your change refers to <name> …, which main removed or renamed`), though its class is `stale_read`?
/// Such a one is never faded nor grouped (spec/policy.md "Moot").
pub fn rests_on_change(message: &str) -> bool {
    message.contains("your change uses ") || (message.contains("your change refers to ") && !message.contains("your change refers to no name"))
}

/// The tier of a queued warning, its facts read from the store.
pub fn tier_of(db: &SqliteStore, policy: &Policy, n: &NotificationRow) -> StoreResult<Tier> {
    let f = facts(db, policy, n)?;
    let class = class_of(n, &f);
    Ok(Tier { class, moot: moot_of(n, class, &f) })
}

fn land_command() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(^|[;&|\s])mascc\s+land\b").expect("a valid pattern"))
}

/// The top-level sessions that ran `mascc land` themselves (a shell call of theirs, not a dry run).
fn landers(db: &SqliteStore) -> StoreResult<Vec<String>> {
    let mut st = db.conn().prepare_cached(
        "SELECT DISTINCT COALESCE(s.parent_id, c.session_id), c.input_json FROM call c LEFT JOIN session s ON s.id = c.session_id
         WHERE c.tool_name = 'Bash' AND c.session_id IS NOT NULL AND c.input_json LIKE '%mascc%land%'",
    )?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
    let mut out = Vec::new();
    for r in rows {
        let (s, input) = r?;
        let cmd = input.and_then(|i| serde_json::from_str::<Value>(&i).ok()).and_then(|v| v.get("command").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
        if land_command().is_match(&cmd) && !cmd.contains("--dry-run") && !cmd.contains("--help") {
            let root = s.split('/').next().unwrap_or(&s).to_string();
            if !out.contains(&root) {
                out.push(root);
            }
        }
    }
    Ok(out)
}

/// What [`class_of`] and [`moot_of`] need of the store, for one queued warning.
pub fn facts(db: &SqliteStore, policy: &Policy, n: &NotificationRow) -> StoreResult<Facts> {
    let root = crate::live::root_of(db, &n.recipient_session)?;
    let mut f = Facts::default();
    if n.kind == "landing" && policy.automation.lander != "harness" {
        let l = landers(db)?;
        f.lands = l.contains(&root) || l.is_empty();
    }
    if n.kind == "isolation_violation" && n.detail_json.as_deref().is_some_and(|d| d.contains("shared_workspace")) {
        f.shared_told = db
            .one::<i64>(
                "SELECT 1 FROM notification WHERE recipient_session = ? AND id <> ? AND kind = 'isolation_violation' AND delivered_at IS NOT NULL
                   AND json_extract(detail_json, '$.violation') = 'shared_workspace' AND json_extract(detail_json, '$.superseded') IS NULL LIMIT 1",
                params![n.recipient_session, n.id],
            )?
            .is_some();
    }
    if OWN_KINDS.contains(&n.kind.as_str()) {
        return Ok(f);
    }
    if let Some(t) = n.source_txn {
        if let Some(src) = db.get_txn(t)? {
            f.source_status = Some(src.status.clone());
            f.liveness = Some(mascc_stig_store::lease::liveness(db, &src, mascc_stig_core::clock::now_ms(), policy.warn.idle_after_ms, policy.warn.dormant_after_ms)?);
            if let Some(r) = n.recipient_txn.map(|r| db.get_txn(r)).transpose()?.flatten() {
                f.same_checkout = r.workspace.id == src.workspace.id;
            }
        }
    }
    if let (Some(path), Some(t), true, Some("open")) = (&n.path, n.source_txn, about_their_change(n), f.source_status.as_deref()) {
        f.no_change = no_change(db, t, path)?;
    }
    if let (Some(path), "stale_read") = (&n.path, n.kind.as_str()) {
        f.reread = db
            .one::<i64>(
                "SELECT 1 FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id LEFT JOIN session s ON s.id = c.session_id
                 WHERE r.kind = 'file' AND r.path = ? AND a.mode = 'read' AND COALESCE(s.parent_id, c.session_id) = ? AND COALESCE(c.ts_post, c.ts_pre) > ? LIMIT 1",
                params![path, root, n.created_at],
            )?
            .is_some();
        f.faded = faded(db, policy, n, path, &root)?;
    }
    Ok(f)
}

/// Did the reader's newest access of `path` (its work's, else its top-level session's) come more than
/// `warn.reads_fade_after` before the warning was queued? False when it can't be told.
fn faded(db: &SqliteStore, policy: &Policy, n: &NotificationRow, path: &str, root: &str) -> StoreResult<bool> {
    let Some(fade) = policy.warn.reads_fade_after_ms else { return Ok(false) };
    let last: Option<i64> = match n.recipient_txn {
        Some(t) => db.one(
            "SELECT MAX(COALESCE(c.ts_post, c.ts_pre)) FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id
             WHERE r.kind = 'file' AND r.path = ? AND c.txn_id = ?",
            params![path, t],
        )?,
        None => db.one(
            "SELECT MAX(COALESCE(c.ts_post, c.ts_pre)) FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id
             LEFT JOIN session s ON s.id = c.session_id WHERE r.kind = 'file' AND r.path = ? AND COALESCE(s.parent_id, c.session_id) = ?",
            params![path, root],
        )?,
    }
    .flatten();
    Ok(last.is_some_and(|t| n.created_at.saturating_sub(t) > fade))
}

/// Is the warning about the source work's change to its file, as live warnings judge it from recorded writes?
fn about_their_change(n: &NotificationRow) -> bool {
    matches!(n.kind.as_str(), "ww" | "stale_read") && n.dedupe_key.starts_with("live:")
}

/// The source work's copy of `path` is its integration branch's (git, in the repository of its workspace). False when
/// it can't be told.
fn no_change(db: &SqliteStore, txn_id: i64, path: &str) -> StoreResult<bool> {
    let Some(src) = db.get_txn(txn_id)? else { return Ok(false) };
    let Some(ctx) = mascc_stig_check::RepoContext::resolve(std::path::Path::new(&src.workspace.locator)) else { return Ok(false) };
    Ok(crate::peek::copy_equals_target(db, &ctx, &src.workspace, src.branch.as_deref(), path)? == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn note(kind: &str, msg: &str, d: Value, dedupe: &str) -> NotificationRow {
        NotificationRow {
            id: 1,
            recipient_session: "a".into(),
            recipient_txn: Some(1),
            source_session: Some("b".into()),
            source_txn: Some(2),
            source_call: None,
            kind: kind.into(),
            severity: "high".into(),
            path: Some("crates/x/src/a.rs".into()),
            message: msg.into(),
            detail_json: Some(d.to_string()),
            dedupe_key: dedupe.into(),
            coalesce_key: None,
            created_at: 10,
            delivered_at: None,
            delivered_call: None,
            created_rev: None,
            delivered_rev: None,
            hook_ms: None,
        }
    }

    #[test]
    fn each_kind_has_its_class() {
        let f = Facts { lands: true, ..Facts::default() };
        let cases = [
            (note("ww", "x", json!({}), "live:1"), "ww"),
            (note("ww", "main changed lines 3–4 overlapping your change", json!({}), "check:1"), "landed_over"),
            (note("write_skew", "x", json!({}), "live:1"), "breaks"),
            (note("stale_read", "Re-read pkg/geo.py", json!({"level": "error"}), "check:1"), "cannot_land"),
            (note("stale_read", "Re-read pkg/geo.py", json!({"level": "warn"}), "check:1"), "stale_read"),
            (note("read_version_mismatch", "x", json!({}), "live:1"), "breaks"),
            (note("stale_read", "x", json!({"precision": "symbol", "reason": "calls", "changes": [{"status": "changed", "facets": ["signature"]}]}), "live:1"), "uses"),
            (note("stale_read", "x", json!({"precision": "symbol", "reason": "calls", "changes": [{"status": "changed", "facets": ["body"]}]}), "live:1"), "stale_read"),
            (note("stale_read", "x", json!({"precision": "symbol", "reason": "calls", "changes": [{"status": "changed", "facets": ["body"], "contract": true}]}), "live:1"), "uses"),
            (note("stale_read", "x", json!({"precision": "symbol", "reason": "reads", "changes": [{"status": "removed", "facets": []}]}), "live:1"), "stale_read"),
            (note("stale_read", "x", json!({"precision": "names", "why": [{"path": "crates/x/src/b.rs", "how": "uses", "word": "f"}]}), "live:1"), "uses"),
            (note("stale_read", "x", json!({"precision": "names", "why": [{"path": "crates/y/src/b.rs", "how": "uses", "word": "f"}]}), "live:1"), "stale_read"),
            (note("stale_read", "x", json!({"precision": "names", "why": [{"path": "README.md", "how": "uses", "word": "f"}]}), "live:1"), "uses"),
            (note("stale_read", "x", json!({"precision": "names", "why": [{"path": "crates/x/src/b.rs", "how": "read-uses", "word": "f"}]}), "live:1"), "stale_read"),
            (note("refresh", "x", json!({"refresh": "not_clean"}), "r"), "sync_conflict"),
            (note("refresh", "mascc merged main", json!({"refresh": "refreshed"}), "r"), "sync"),
            (note("refresh", "x. Your code still uses the old version; update it:", json!({"refresh": "refreshed"}), "r"), "uses"),
            (note("landing", "x", json!({"result": "rejected"}), "auto:1"), "landing_rejected"),
            (note("landing", "x", json!({"result": "would-land"}), "auto:1"), "landing"),
            (note("isolation_violation", "x", json!({"violation": "cross_workspace"}), "check:1"), "cross_workspace"),
            (note("isolation_violation", "x", json!({"violation": "shared_workspace"}), "s"), "shared_checkout_first"),
            (note("phantom", "x", json!({}), "live:1"), "phantom"),
            (note("duplicate", "x", json!({"duplicate": "names", "same_file": true}), "dup:names:1:2"), "duplicate_same_file"),
            (note("duplicate", "x", json!({"duplicate": "names", "same_file": false}), "dup:names:1:2"), "duplicate"),
            (note("duplicate", "x", json!({"duplicate": "lines", "same_file": false}), "dup:lines:1:2"), "duplicate"),
            (note("dirty_read", "x", json!({}), "check:1"), "other"),
            (note("dirty_read", "x", json!({}), "peek:dropped:1:a"), "uses"),
        ];
        for (n, want) in cases {
            assert_eq!(class_of(&n, &f), want, "{} {}", n.kind, n.detail_json.as_deref().unwrap_or(""));
        }
        let told = Facts { shared_told: true, ..Facts::default() };
        assert_eq!(class_of(&note("isolation_violation", "x", json!({"violation": "shared_workspace"}), "s"), &told), "shared_checkout");
        assert_eq!(class_of(&note("landing", "x", json!({"result": "rejected"}), "auto:1"), &Facts::default()), "other_role");
        let landed = Facts { source_status: Some("committed".into()), ..Facts::default() };
        assert_eq!(class_of(&note("duplicate", "x", json!({"same_file": true}), "dup:names:1:2"), &landed), "duplicate", "after a landing: the digest");
    }

    #[test]
    fn moot_when_the_other_work_went_away_or_the_agent_re_read() {
        let stale = note("stale_read", "x", json!({}), "live:1");
        let ww = note("ww", "x", json!({}), "live:1");
        let f = |status: &str, reread: bool, same: bool| Facts { source_status: Some(status.into()), reread, same_checkout: same, ..Facts::default() };
        assert_eq!(moot_of(&ww, "ww", &f("aborted", false, false)), Some("aborted"));
        assert_eq!(moot_of(&ww, "ww", &f("committed", false, false)), None);
        assert_eq!(moot_of(&stale, "stale_read", &f("committed", false, false)), Some("landed"));
        assert_eq!(moot_of(&stale, "uses", &f("committed", false, false)), None);
        assert_eq!(moot_of(&stale, "stale_read", &f("open", true, false)), None, "their change is not in its copy");
        assert_eq!(moot_of(&stale, "stale_read", &f("open", true, true)), Some("reread"));
        let dropped = note("dirty_read", "x", json!({}), "peek:dropped:1:a");
        assert_eq!(moot_of(&dropped, "uses", &f("aborted", false, false)), None);
        let refresh = note("refresh", "x", json!({}), "r");
        assert_eq!(moot_of(&refresh, "sync", &f("aborted", true, true)), None);
        let equal = Facts { source_status: Some("open".into()), no_change: true, ..Facts::default() };
        assert_eq!(moot_of(&ww, "ww", &equal), Some("no change"), "their copy is the integration branch's");
        assert_eq!(moot_of(&stale, "stale_read", &equal), Some("no change"));
    }

    #[test]
    fn a_faded_read_is_moot_unless_the_work_depends_on_it() {
        let faded = Facts { source_status: Some("open".into()), faded: true, ..Facts::default() };
        let stale = note("stale_read", "docs/a.md: bob changed line 7 in their uncommitted work. You read lines 1–7 of it.", json!({}), "live:1");
        assert_eq!(moot_of(&stale, "stale_read", &faded), Some("faded read"));
        assert_eq!(moot_of(&stale, "uses", &faded), None, "its code uses what changed");
        assert_eq!(moot_of(&stale, "cannot_land", &faded), None, "it stops the landing");
        let body = note("stale_read", "a.py: main changed L4 since your snapshot — your change uses f, whose body changed", json!({}), "check:1");
        assert_eq!(moot_of(&body, "stale_read", &faded), None);
        let none = note("stale_read", "a.md: main changed L7 — Nothing needs to change: your change refers to no name that main removed", json!({}), "check:1");
        assert_eq!(moot_of(&none, "stale_read", &faded), Some("faded read"));
        assert_eq!(moot_of(&stale, "stale_read", &Facts { faded: false, ..faded.clone() }), None);
    }

    #[test]
    fn near_names() {
        assert!(near("crates/x/src/a.rs", "crates/x/src/b.rs"));
        assert!(!near("crates/x/src/a.rs", "crates/y/src/b.rs"));
        assert!(!near("crates/x/src/a.rs", "sdk/ts/src/b.ts"));
        assert!(near("README.md", "docs/guide.md"));
        assert!(near("config.yaml", "app.py"));
        assert!(near("src/a.py", "lib/b.py"));
    }
}
