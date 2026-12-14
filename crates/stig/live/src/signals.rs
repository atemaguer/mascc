//! How warnings reach an agent (the policy's `signals`, spec/policy.md): a delivery level per kind
//! (`interrupt`: at the agent's next tool call; `digest`: held for a natural break or a request; `silent`: recorded,
//! shown by `mascc status --warnings` and to SDK listeners that ask), chosen per kind or by the tiers
//! ([`crate::tiers`]), a ceiling on interruptions per session per hour, subscriptions, and the filter an
//! SDK listener gives (Invalidations, Watch), applied by the coordinator before it sends anything.
//!
//! None of this changes what blocks a landing: that is the rules' level (`rules`), judged by the landing check.

use mascc_stig_core::policy::{name_glob, Subscription};
use mascc_stig_core::{NotificationRow, Policy};
use mascc_stig_store::{SqliteStore, Store, StoreResult};

use crate::tiers::Tier;
use serde_json::Value;

/// What an SDK listener (or a hook at a boundary) asks of a delivery.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TakeOptions {
    /// A boundary (the agent committed, or its tests passed): `digest` warnings are delivered too.
    pub boundary: bool,
    /// `silent` warnings are delivered too (an SDK listener that asks for them).
    pub silent: bool,
    /// Only warnings that match (the others stay queued).
    pub filter: Option<WarningFilter>,
    /// A prompt (`UserPromptSubmit`): only what interrupts is delivered; `digest` warnings stay for the next tool call
    /// or natural break, and a digest the turn's end made due stays due.
    pub interrupt_only: bool,
    /// A delivery right after this step's sync: advice held for a sync (`hold: refresh`) queued after the notification
    /// of this id stays queued, as at a delivery before the sync. The sync didn't see it (a check that started before
    /// the merge queued it while the sync ran), so it may announce a merge the workspace now has; the next step's sync
    /// answers it, or merges what it is about.
    pub held_after: Option<i64>,
    /// The call whose answer this delivery is: an arrival note that call's read queued comes with it
    /// ([`crate::arrival`]), whatever the break.
    pub call: Option<i64>,
}

/// A filter of warnings: by path glob, by name (a word or symbol the warning is about) and by kind. A warning matches
/// when it matches every list that is not empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WarningFilter {
    pub paths: Vec<String>,
    pub names: Vec<String>,
    pub kinds: Vec<String>,
}

impl WarningFilter {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.names.is_empty() && self.kinds.is_empty()
    }

    /// Does a warning (its kind, path, and the words it is about) match?
    pub fn matches<'a>(&self, kind: &str, path: Option<&str>, words: impl IntoIterator<Item = &'a str>) -> bool {
        if !self.kinds.is_empty() && !self.kinds.iter().any(|k| k == kind) {
            return false;
        }
        if !self.paths.is_empty() {
            let sub = Subscription { paths: self.paths.clone(), ..Subscription::default() };
            if !path.is_some_and(|p| sub.path_matches(p)) {
                return false;
            }
        }
        if !self.names.is_empty() {
            let sub = Subscription { names: self.names.clone(), ..Subscription::default() };
            if sub.name_matches(words).is_none() {
                return false;
            }
        }
        true
    }

    /// Does a queued warning match?
    pub fn matches_row(&self, n: &NotificationRow) -> bool {
        let w = row_words(n);
        self.matches(&n.kind, n.path.as_deref(), w.iter().map(String::as_str))
    }
}

/// The words a queued warning is about: its names words, its symbols, and the words of its first line.
pub fn row_words(n: &NotificationRow) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(d) = n.detail_json.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()) {
        for w in d.get("words").and_then(Value::as_array).into_iter().flatten() {
            if let Some(s) = w.as_str() {
                out.push(s.to_lowercase());
            }
        }
        for c in d.get("changes").and_then(Value::as_array).into_iter().flatten() {
            if let Some(s) = c.get("symbol").and_then(Value::as_str) {
                out.push(s.to_lowercase());
                if let Some(last) = s.rsplit('.').next() {
                    out.push(last.to_lowercase());
                }
            }
        }
    }
    out.extend(mascc_stig_lang::names::words(n.message.split('\n').next().unwrap_or("")));
    out
}

/// The task and the agent label of a warning's recipient.
pub fn recipient_of(db: &SqliteStore, n: &NotificationRow) -> StoreResult<(Option<String>, Option<String>)> {
    let task = match n.recipient_txn {
        Some(t) => db.get_txn(t)?.and_then(|t| t.task_key),
        None => None,
    };
    let agent = db
        .one::<Option<String>>("SELECT COALESCE(s.label, ps.label) FROM session s LEFT JOIN session ps ON ps.id = s.parent_id WHERE s.id = ?", [&n.recipient_session])?
        .flatten();
    Ok((task, agent))
}

/// The delivery level of a queued warning for its recipient, and its tier: `signals.delivery.<kind>` when the policy
/// names the kind, else its tier class's level (`signals.tier`, the profile's, the default: [`crate::tiers`]), raised
/// to `interrupt` when a subscription of the recipient names the kind.
pub fn level_of(db: &SqliteStore, policy: &Policy, n: &NotificationRow, task: Option<&str>, agent: Option<&str>) -> StoreResult<(&'static str, Tier)> {
    // An arrival note never interrupts (signals.arrival switches it off): the digest, which its own read's answer is a
    // break for (crate::arrival).
    if n.kind == crate::arrival::KIND {
        return Ok(("digest", Tier { class: crate::arrival::KIND, moot: None }));
    }
    let (tier, level) = if mascc_stig_core::policy::tiers_off() {
        let l = policy.signals.level(&n.kind);
        (Tier { class: "", moot: None }, if l == "tier" { "interrupt" } else { l })
    } else {
        let tier = crate::tiers::tier_of(db, policy, n)?;
        (tier, policy.signals.resolve(&n.kind, tier.effective()))
    };
    if level != "interrupt" && tier.moot.is_none() && policy.signals.subscriptions.iter().any(|s| s.applies(task, agent) && s.kinds.contains(&n.kind)) {
        return Ok(("interrupt", tier));
    }
    Ok((level, tier))
}

/// The ceiling on interruptions for the session `root`, and whose interruptions it counts: the policy's
/// (`signals.budget`), per session; or, when the attach of the session's work set its own
/// (`mascc workspace attach --interruptions-per-hour`), that one, counted for the work across its sessions (a host may
/// start a session per turn).
pub fn ceiling(db: &SqliteStore, policy: &Policy, root: &str) -> StoreResult<Ceiling> {
    let ws: Option<Option<String>> = db.one("SELECT workspace_id FROM session WHERE id = ?", [root])?;
    if let Some(ws) = ws.flatten() {
        if let Some(n) = mascc_stig_store::shared::work_limits(db, &ws).interruptions_per_hour {
            return Ok(Ceiling { per_hour: n, scope: format!("work:{ws}"), work: true });
        }
    }
    Ok(Ceiling { per_hour: policy.signals.budget, scope: root.to_string(), work: false })
}

/// A ceiling on interruptions ([`ceiling`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling {
    /// Interruptions an hour (0: no ceiling).
    pub per_hour: i64,
    /// Whose interruptions count ([`interruptions`]): the session's root, or `work:<workspace id>`.
    pub scope: String,
    /// Set by the work's attach.
    pub work: bool,
}

/// The meta key of a session's interruptions (their times, the last hour's).
fn interrupts_key(root: &str) -> String {
    format!("signals:interrupts:{root}")
}

/// When the session (its root) was interrupted by warnings in the hour before `now`.
pub fn interruptions(db: &SqliteStore, root: &str, now: i64) -> StoreResult<Vec<i64>> {
    Ok(db
        .get_meta(&interrupts_key(root))?
        .map(|v| v.split(',').filter_map(|t| t.parse::<i64>().ok()).filter(|t| *t > now - 3_600_000 && *t <= now).collect())
        .unwrap_or_default())
}

/// Count one interruption of the session (its root) at `now`.
pub fn add_interruption(db: &SqliteStore, root: &str, now: i64) -> StoreResult<()> {
    let mut v = interruptions(db, root, now)?;
    v.push(now);
    db.set_meta(&interrupts_key(root), Some(&v.iter().map(i64::to_string).collect::<Vec<_>>().join(",")))
}

/// The meta key that says the session's turn ended: its next delivery is a natural break (the digest comes).
fn turn_key(root: &str) -> String {
    format!("signals:turn-ended:{root}")
}

/// The session's (its root's) turn ended: the digest comes at its next delivery.
pub fn turn_ended(db: &SqliteStore, root: &str) -> StoreResult<()> {
    db.set_meta(&turn_key(root), Some("1"))
}

/// Did the session's turn end since its last delivery?
pub fn after_turn(db: &SqliteStore, root: &str) -> StoreResult<bool> {
    Ok(db.get_meta(&turn_key(root))?.is_some())
}

/// The digest that a turn's end made due was delivered.
pub fn turn_digested(db: &SqliteStore, root: &str) -> StoreResult<()> {
    db.set_meta(&turn_key(root), None)
}

/// The tokens an agent pays for a text: about one per four characters.
pub fn tokens(text: &str) -> i64 {
    (mascc_stig_lang::js::utf16_len(text) as i64 + 3) / 4
}

/// The size of a text the agent was given: (characters, tokens).
pub fn size(text: &str) -> (i64, i64) {
    (text.chars().count() as i64, tokens(text))
}

/// What a delivery gave the agent, recorded with its warnings (`detail_json.delivered`, spec/store.md): for each, the
/// size of its lines as the hook printed them (`chars`, `tokens`: its sentence, envelope and hunks); the delivery's
/// first warning also has the size of the whole text (`deliveryChars`, `deliveryTokens`: the header and the other
/// lines included). So what warnings cost can be measured from the store.
pub fn record_delivered(db: &SqliteStore, items: &[(i64, (i64, i64))], whole: Option<(i64, i64)>) -> StoreResult<()> {
    let mut st = db.conn().prepare_cached("UPDATE notification SET detail_json = json_set(COALESCE(detail_json, '{}'), '$.delivered', json(?)) WHERE id = ?")?;
    for (i, (id, (chars, tokens))) in items.iter().enumerate() {
        let mut d = serde_json::json!({ "chars": chars, "tokens": tokens });
        if let (0, Some((wc, wt))) = (i, whole) {
            d["deliveryChars"] = serde_json::json!(wc);
            d["deliveryTokens"] = serde_json::json!(wt);
        }
        st.execute(mascc_stig_store::rusqlite::params![d.to_string(), id])?;
    }
    Ok(())
}

/// Does a subscription glob name a task or agent? (`*` matches any run of characters.)
pub fn glob(pattern: &str, name: &str) -> bool {
    name_glob(pattern, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_matches_every_list_it_has() {
        let f = WarningFilter { paths: vec!["docs/".into()], names: vec!["Install".into()], kinds: vec![] };
        assert!(f.matches("stale_read", Some("docs/guide.md"), ["install", "setup"]));
        assert!(!f.matches("stale_read", Some("src/a.py"), ["install"]));
        assert!(!f.matches("stale_read", Some("docs/guide.md"), ["setup"]));
        let k = WarningFilter { kinds: vec!["ww".into()], ..WarningFilter::default() };
        assert!(k.matches("ww", None, []) && !k.matches("stale_read", None, []));
        assert!(WarningFilter::default().is_empty());
        assert_eq!(tokens("abcde"), 2);
    }
}
