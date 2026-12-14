//! The server's leases (spec/daemon.md "Leases"): a session's claim with a TTL, kept alive by `lease_keepalive` or by
//! any request that names the session. Attached to it: the open transactions the session (or its subagents) worked
//! in. While the lease lives, keepalives renew those transactions' store leases (store.md §5.2); when it expires or
//! is revoked, the server expires them at once, as the store's own expiry does (locks and reservation released,
//! readers told; the work stays open and landable; prepared work does not expire). Grants, revocations and
//! expiries are `lifecycle` rows, so they have a revision and watches see them.
//!
//! Leases live in the server's memory: after a restart a keepalive answers `lease-expired` and the client grants a
//! new one.

use mascc_stig_core::clock::now_ms;
use mascc_stig_core::policy::load_policy;
use mascc_stig_git::context::RepoContext;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// The TTL of a grant that names none, in seconds.
pub const DEFAULT_TTL_S: f64 = 60.0;
/// The longest TTL a grant may ask for, in seconds (a day).
pub const MAX_TTL_S: f64 = 86_400.0;

#[derive(Debug, Clone)]
pub struct Lease {
    pub id: i64,
    pub session: String,
    pub ttl: Duration,
    pub expires: Instant,
}

#[derive(Debug, Default)]
pub struct Leases {
    by_id: HashMap<i64, Lease>,
    next: i64,
}

/// The open transactions a session (or one of its subagents) worked in.
pub fn attached_txns(db: &SqliteStore, session: &str) -> StoreResult<Vec<(i64, String)>> {
    let mut st = db.conn().prepare(
        "SELECT DISTINCT t.id, t.locator FROM txn_workspace t JOIN call c ON c.txn_id = t.id
          WHERE t.status = 'open' AND (c.session_id = ?1 OR c.session_id LIKE ?1 || '/%') ORDER BY t.id",
    )?;
    let rows = st.query_map([session], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Renew the store leases of a session's open transactions (each with its workspace's `lease.ttl`).
pub fn renew_attached(db: &SqliteStore, ctx: &RepoContext, session: &str) -> StoreResult<()> {
    let now = now_ms();
    for (id, root) in attached_txns(db, session)? {
        let ttl = load_policy(Some(Path::new(&root)), &ctx.repo.common_dir).map(|p| p.lease_ttl_ms).unwrap_or_else(|_| mascc_stig_core::policy::default_policy().lease_ttl_ms);
        db.renew_lease(id, now, ttl)?;
    }
    Ok(())
}

/// Expire a session's open transactions now (`event`: lease_revoke or lease_expired, recorded with the lease id).
/// Returns the transactions expired.
pub fn release(db: &SqliteStore, lease: &Lease, event: &str) -> StoreResult<Vec<i64>> {
    let now = now_ms();
    let ids: Vec<i64> = attached_txns(db, &lease.session)?.into_iter().map(|(id, _)| id).collect();
    db.with_tx(|db| {
        for id in &ids {
            if mascc_stig_store::lease::prepared_state(db, *id)?.is_some() {
                continue;
            }
            db.conn().execute("UPDATE txn SET lease_expires_at = ?1 WHERE id = ?2 AND status = 'open' AND lease_expires_at IS NOT NULL AND lease_expires_at >= ?1", [now - 1, *id])?;
        }
        db.insert_lifecycle(Some(&lease.session), event, now, Some(&json!({ "lease": lease.id, "txns": ids })))
    })?;
    mascc_stig_store::lease::expire_leases(db, now)
}

impl Leases {
    pub fn grant(&mut self, db: &SqliteStore, ctx: &RepoContext, session: &str, ttl: Duration) -> StoreResult<Lease> {
        db.with_tx(|db| db.insert_lifecycle(Some(session), "lease_grant", now_ms(), Some(&json!({ "lease": self.next + 1, "ttl": ttl.as_secs_f64() }))))?;
        self.next += 1;
        let mut l = Lease { id: self.next, session: session.to_string(), ttl, expires: Instant::now() + ttl };
        renew_attached(db, ctx, session)?;
        // The TTL starts when the grant is answered: a slow store must not eat into it.
        l.expires = Instant::now() + ttl;
        self.by_id.insert(l.id, l.clone());
        Ok(l)
    }

    /// Keep a lease alive: its TTL starts again. None: unknown or expired.
    pub fn keepalive(&mut self, id: i64) -> Option<Lease> {
        let l = self.by_id.get_mut(&id)?;
        if l.expires <= Instant::now() {
            return None;
        }
        l.expires = Instant::now() + l.ttl;
        Some(l.clone())
    }

    /// A keepalive of lease `id` is answered: its TTL starts again from now, as at the keepalive's start (between the
    /// two, the store's renewals can take longer than the TTL on a loaded machine, and the client counts from the
    /// answer). None: it expired meanwhile (or was revoked).
    pub fn answered(&mut self, id: i64) -> Option<Lease> {
        let l = self.by_id.get_mut(&id)?;
        l.expires = l.expires.max(Instant::now() + l.ttl);
        Some(l.clone())
    }

    /// A request named this session: its lease (if any) is alive again.
    pub fn touch_session(&mut self, session: &str) {
        let now = Instant::now();
        for l in self.by_id.values_mut() {
            if l.session == session && l.expires > now {
                l.expires = now + l.ttl;
            }
        }
    }

    pub fn revoke(&mut self, id: i64) -> Option<Lease> {
        let l = self.by_id.remove(&id)?;
        (l.expires > Instant::now()).then_some(l)
    }

    /// Take the leases that ran out.
    pub fn take_expired(&mut self) -> Vec<Lease> {
        let now = Instant::now();
        let gone: Vec<i64> = self.by_id.values().filter(|l| l.expires <= now).map(|l| l.id).collect();
        gone.into_iter().filter_map(|id| self.by_id.remove(&id)).collect()
    }

    pub fn list(&self) -> Vec<Lease> {
        let mut v: Vec<Lease> = self.by_id.values().cloned().collect();
        v.sort_by_key(|l| l.id);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(ttl_ms: u64, expires_in_ms: u64) -> Leases {
        let ttl = Duration::from_millis(ttl_ms);
        let mut ls = Leases { next: 1, ..Default::default() };
        ls.by_id.insert(1, Lease { id: 1, session: "s".into(), ttl, expires: Instant::now() + Duration::from_millis(expires_in_ms) });
        ls
    }

    #[test]
    fn an_answered_keepalive_has_a_whole_ttl_from_the_answer() {
        let mut ls = with(1_000, 1_000);
        let at_start = ls.keepalive(1).unwrap().expires;
        // The store's renewals took a while: the answer starts the TTL again.
        std::thread::sleep(Duration::from_millis(20));
        let answered = ls.answered(1).unwrap().expires;
        assert!(answered >= at_start + Duration::from_millis(20), "{at_start:?} {answered:?}");
        assert!(answered >= Instant::now() + Duration::from_millis(900));
    }

    #[test]
    fn an_answer_never_shortens_a_lease_nor_brings_one_back() {
        let mut ls = with(1_000, 5_000);
        let before = ls.list()[0].expires;
        assert_eq!(ls.answered(1).unwrap().expires, before);
        let mut ls = with(1_000, 0);
        assert_eq!(ls.take_expired().len(), 1);
        assert!(ls.answered(1).is_none(), "expired while the keepalive ran: lease-expired");
    }
}
