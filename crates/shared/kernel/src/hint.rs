//! Notify after commit, and waiting from a cursor.
//!
//! The [`Hint`] is content-free: a counter per tenant that a backend bumps after each commit (Postgres: from
//! LISTEN/NOTIFY). It says only "something may have changed"; readers always read the log. [`wait_from`] takes the
//! hint's generation *before* it reads, so a commit between its read and its wait changes the generation and the wait
//! returns at once: nothing between "check" and "wait" is lost.

use crate::store::{check_limit, Event, Page, Revision, Store, Tenant};
use crate::Result;
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// A per-tenant commit counter that waiters can block on.
#[derive(Debug, Default)]
pub struct Hint {
    generations: Mutex<HashMap<Tenant, u64>>,
    changed: Condvar,
}

impl Hint {
    pub fn new() -> Hint {
        Hint::default()
    }

    /// The tenant's generation now.
    pub fn generation(&self, tenant: &Tenant) -> u64 {
        *self.lock().get(tenant).unwrap_or(&0)
    }

    /// Something of `tenant` may have changed.
    pub fn notify(&self, tenant: &Tenant) {
        *self.lock().entry(tenant.clone()).or_insert(0) += 1;
        self.changed.notify_all();
    }

    /// Wait until the tenant's generation is not `seen`, or `timeout` passes. Returns the generation then.
    pub fn wait(&self, tenant: &Tenant, seen: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut g = self.lock();
        loop {
            let now_gen = *g.get(tenant).unwrap_or(&0);
            let now = Instant::now();
            if now_gen != seen || now >= deadline {
                return now_gen;
            }
            g = self.changed.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Tenant, u64>> {
        self.generations.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// How [`wait_from`] waits.
#[derive(Debug, Clone, Copy)]
pub struct WaitOptions {
    /// At most this many matching events per answer (a revision's events are not split).
    pub limit: usize,
    /// Give up after this long, with an empty page.
    pub timeout: Duration,
    /// Re-read at least this often, for commits the hint cannot see (another process).
    pub poll: Duration,
}

impl Default for WaitOptions {
    fn default() -> WaitOptions {
        WaitOptions { limit: 256, timeout: Duration::from_secs(30), poll: Duration::from_millis(500) }
    }
}

/// Wait for events of `tenant` from `cursor` (inclusive) that `filter` accepts (all, without one). Returns them as
/// soon as there are any, or an empty page when the timeout passes; either way `next` is where to wait from next
/// (past the events the filter skipped). [`crate::Error::Compacted`] if the cursor is below what is kept.
pub fn wait_from(store: &dyn Store, tenant: &Tenant, cursor: Revision, opts: &WaitOptions, filter: Option<&dyn Fn(&Event) -> bool>) -> Result<Page> {
    check_limit(opts.limit)?;
    let deadline = Instant::now() + opts.timeout;
    let mut cursor = cursor;
    loop {
        let seen = store.hint().generation(tenant);
        let page = store.read(tenant, cursor, opts.limit)?;
        let caught_up = page.next > page.as_of;
        let events: Vec<Event> = match filter {
            Some(f) => page.events.into_iter().filter(|e| f(e)).collect(),
            None => page.events,
        };
        cursor = page.next;
        if !events.is_empty() {
            return Ok(Page { events, as_of: page.as_of, next: page.next });
        }
        if !caught_up {
            continue;
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(Page { events: vec![], as_of: page.as_of, next: cursor });
        }
        store.hint().wait(tenant, seen, (deadline - now).min(opts.poll));
    }
}
