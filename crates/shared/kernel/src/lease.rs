//! Leases with fencing tokens, written once over the [`Txn`] primitives so every backend agrees.
//!
//! A lease is a record in the reserved table `kernel.lease` (key: its name). Its token is the revision of the
//! transaction that acquired it: revisions only grow, so a later holder's token is always larger, and a resource that
//! remembers the largest token it has seen can refuse an older holder too. Renewal keeps the token.
//!
//! Each change of holder is an ordinary event on the stream `kernel.lease/<name>`: `kernel.lease.acquired`,
//! `kernel.lease.released` and `kernel.lease.expired` (data: the lease as JSON). The expiry is written by whoever
//! notices first: [`reap_expired`], or an acquire that finds the lease expired.

use crate::store::{check_name, Revision, Store, Tenant, Transacted, Txn, TxnEnd};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// The reserved table leases are kept in (key: the lease's name; value: the [`Lease`] as JSON). Readable like any table.
pub const LEASE_TABLE: &str = "kernel.lease";
pub const ACQUIRED: &str = "kernel.lease.acquired";
pub const RELEASED: &str = "kernel.lease.released";
pub const EXPIRED: &str = "kernel.lease.expired";

/// The stream a lease's changes of holder are appended to.
pub fn lease_stream(name: &str) -> String {
    format!("kernel.lease/{name}")
}

/// The durations the store grants: a request is clamped to `[min, max]`; no request gets `default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseBounds {
    pub min: Duration,
    pub max: Duration,
    pub default: Duration,
}

impl Default for LeaseBounds {
    fn default() -> LeaseBounds {
        LeaseBounds { min: Duration::from_secs(1), max: Duration::from_secs(3600), default: Duration::from_secs(60) }
    }
}

impl LeaseBounds {
    /// The duration granted for a request, in ms.
    pub fn grant(&self, requested: Option<Duration>) -> i64 {
        let d = requested.unwrap_or(self.default).clamp(self.min, self.max.max(self.min));
        d.as_millis() as i64
    }
}

/// A lease as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub name: String,
    pub holder: String,
    /// The fencing token: the revision at which it was acquired.
    pub token: Revision,
    pub acquired_at_ms: i64,
    /// It is expired from this time on (by the store's clock).
    pub expires_at_ms: i64,
    /// The duration last granted.
    pub ttl_ms: i64,
}

impl Lease {
    pub fn expired_at(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_at_ms
    }
}

pub(crate) fn decode(name: &str, value: &[u8]) -> Result<Lease> {
    serde_json::from_slice(value).map_err(|e| Error::Corrupt(format!("lease {name}: {e}")))
}

fn encode(l: &Lease) -> Vec<u8> {
    serde_json::to_vec(l).expect("a lease serialises")
}

fn load(txn: &mut dyn Txn, name: &str) -> Result<Option<Lease>> {
    match txn.get_raw(LEASE_TABLE, name)? {
        Some(r) => decode(name, &r.value).map(Some),
        None => Ok(None),
    }
}

fn event(txn: &mut dyn Txn, kind: &str, l: &Lease) -> Result<()> {
    txn.append_raw(&lease_stream(&l.name), kind, &encode(l)).map(|_| ())
}

fn expire(txn: &mut dyn Txn, l: &Lease) -> Result<()> {
    txn.delete_raw(LEASE_TABLE, &l.name)?;
    event(txn, EXPIRED, l)
}

/// The lease `name` if `token` is its current, unexpired token.
fn current(txn: &mut dyn Txn, name: &str, token: Revision) -> Result<Lease> {
    check_name("lease", name)?;
    let now = txn.now_ms();
    let l = load(txn, name)?;
    let live = l.filter(|l| !l.expired_at(now));
    match live {
        Some(l) if l.token == token => Ok(l),
        other => Err(Error::StaleToken { name: name.to_string(), presented: token, current: other.map(|l| l.token) }),
    }
}

pub(crate) fn acquire(txn: &mut dyn Txn, name: &str, holder: &str, ttl: Option<Duration>) -> Result<Lease> {
    check_name("lease", name)?;
    check_name("holder", holder)?;
    let now = txn.now_ms();
    if let Some(l) = load(txn, name)? {
        if !l.expired_at(now) {
            return Err(Error::LeaseHeld { name: name.to_string(), holder: l.holder, token: l.token, expires_at_ms: l.expires_at_ms });
        }
        expire(txn, &l)?;
    }
    let ttl_ms = txn.lease_bounds().grant(ttl);
    let l = Lease { name: name.to_string(), holder: holder.to_string(), token: txn.revision(), acquired_at_ms: now, expires_at_ms: now + ttl_ms, ttl_ms };
    txn.put_raw(LEASE_TABLE, name, &encode(&l))?;
    event(txn, ACQUIRED, &l)?;
    Ok(l)
}

pub(crate) fn renew(txn: &mut dyn Txn, name: &str, token: Revision, ttl: Option<Duration>) -> Result<Lease> {
    let mut l = current(txn, name, token)?;
    l.ttl_ms = txn.lease_bounds().grant(ttl);
    l.expires_at_ms = txn.now_ms() + l.ttl_ms;
    txn.put_raw(LEASE_TABLE, name, &encode(&l))?;
    Ok(l)
}

pub(crate) fn release(txn: &mut dyn Txn, name: &str, token: Revision) -> Result<()> {
    let l = current(txn, name, token)?;
    txn.delete_raw(LEASE_TABLE, name)?;
    event(txn, RELEASED, &l)
}

pub(crate) fn fence(txn: &mut dyn Txn, name: &str, token: Revision) -> Result<Lease> {
    current(txn, name, token)
}

pub(crate) fn get(txn: &mut dyn Txn, name: &str) -> Result<Option<Lease>> {
    check_name("lease", name)?;
    load(txn, name)
}

pub(crate) fn expire_if_due(txn: &mut dyn Txn, name: &str) -> Result<Option<Lease>> {
    check_name("lease", name)?;
    let now = txn.now_ms();
    match load(txn, name)? {
        Some(l) if l.expired_at(now) => {
            expire(txn, &l)?;
            Ok(Some(l))
        }
        _ => Ok(None),
    }
}

/// The lease `stored` extended to `now + ttl` (clamped to `bounds`), if `token` is its current, unexpired token: what a
/// backend's [`Store::touch_lease`] writes back, with the record's revision unchanged.
pub fn touched(name: &str, stored: Option<&[u8]>, token: Revision, now_ms: i64, bounds: &LeaseBounds, ttl: Option<Duration>) -> Result<(Lease, Vec<u8>)> {
    check_name("lease", name)?;
    let l = stored.map(|v| decode(name, v)).transpose()?;
    match l.filter(|l| !l.expired_at(now_ms)) {
        Some(mut l) if l.token == token => {
            l.ttl_ms = bounds.grant(ttl);
            l.expires_at_ms = now_ms + l.ttl_ms;
            let v = encode(&l);
            Ok((l, v))
        }
        other => Err(Error::StaleToken { name: name.to_string(), presented: token, current: other.map(|l| l.token) }),
    }
}

/// Remove the tenant's expired leases (by the store's clock), each with a `kernel.lease.expired` event, in one write
/// transaction. Takes no revision when nothing has expired. Returns the leases it expired.
pub fn reap_expired(store: &dyn Store, tenant: &Tenant) -> Result<Vec<Lease>> {
    let mut reaped = vec![];
    let done: Transacted = store.transact(tenant, &mut |txn| {
        reaped.clear();
        let now = txn.now_ms();
        let mut after: Option<String> = None;
        loop {
            let page = txn.scan_raw(LEASE_TABLE, "", after.as_deref(), 256)?;
            let Some(last) = page.last() else { break };
            after = Some(last.key.clone());
            for r in &page {
                let l = decode(&r.key, &r.value)?;
                if l.expired_at(now) {
                    reaped.push(l);
                }
            }
        }
        for l in &reaped {
            expire(txn, l)?;
        }
        Ok(if reaped.is_empty() { TxnEnd::Rollback(vec![]) } else { TxnEnd::Commit(vec![]) })
    })?;
    Ok(if done.revision.is_some() { reaped } else { vec![] })
}

/// [`reap_expired`] for every tenant. Returns (tenant, lease) for each lease expired.
pub fn reap_all(store: &dyn Store) -> Result<Vec<(Tenant, Lease)>> {
    let mut out = vec![];
    for t in store.tenants()? {
        for l in reap_expired(store, &t)? {
            out.push((t.clone(), l));
        }
    }
    Ok(out)
}
