//! The in-memory backend. One lock per tenant: writers of one tenant are serialised (so its revisions are gapless and
//! in commit order), writers of different tenants run in parallel, as a Postgres backend's would. A write transaction
//! stages its changes and applies them at commit; a rollback drops them.

use crate::migrate::{Component, Migrated};
use crate::store::{
    check_limit, check_name, read_start, Event, Page, Record, RecordPage, Revision, Store, StoreConfig, StreamPage, Tenant,
    Transacted, Txn, TxnEnd,
};
use crate::{Error, Hint, LeaseBounds, Result};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

#[derive(Debug)]
struct TenantState {
    head: Revision,
    oldest: Revision,
    records: BTreeMap<(String, String), Record>,
    /// stream → (last sequence, oldest sequence kept)
    streams: HashMap<String, (u64, u64)>,
    /// In (revision, index) order.
    events: Vec<Event>,
}

impl Default for TenantState {
    fn default() -> TenantState {
        TenantState { head: 0, oldest: 1, records: BTreeMap::new(), streams: HashMap::new(), events: vec![] }
    }
}

type Shared = Arc<Mutex<TenantState>>;

/// The in-memory store.
pub struct MemoryStore {
    config: StoreConfig,
    hint: Hint,
    tenants: RwLock<BTreeMap<Tenant, Shared>>,
    components: Mutex<BTreeMap<String, u32>>,
}

impl MemoryStore {
    pub fn new(config: StoreConfig) -> MemoryStore {
        MemoryStore { config, hint: Hint::new(), tenants: RwLock::new(BTreeMap::new()), components: Mutex::new(BTreeMap::new()) }
    }

    fn tenant(&self, t: &Tenant) -> Option<Shared> {
        self.tenants.read().unwrap_or_else(|e| e.into_inner()).get(t).cloned()
    }

    fn tenant_or_new(&self, t: &Tenant) -> Shared {
        if let Some(s) = self.tenant(t) {
            return s;
        }
        self.tenants.write().unwrap_or_else(|e| e.into_inner()).entry(t.clone()).or_default().clone()
    }

    /// Bring `component` to its latest version. Each step runs with the store (data steps use [`Store::write`]); the
    /// version is recorded after each step.
    pub fn migrate(&self, component: &Component<MemoryStore>) -> Result<Migrated> {
        component.validate()?;
        let mut versions = self.components.lock().unwrap_or_else(|e| e.into_inner());
        let from = versions.get(&component.name).copied().unwrap_or(0);
        for m in component.pending(from)? {
            (m.up)(self)?;
            versions.insert(component.name.clone(), m.version);
        }
        Ok(Migrated { component: component.name.clone(), from, to: component.latest() })
    }
}

fn lock(s: &Shared) -> MutexGuard<'_, TenantState> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

struct MemTxn<'a> {
    st: &'a TenantState,
    tenant: &'a Tenant,
    rev: Revision,
    now: i64,
    bounds: LeaseBounds,
    /// Staged records: None is a delete.
    records: BTreeMap<(String, String), Option<Record>>,
    seqs: HashMap<String, u64>,
    events: Vec<Event>,
    /// Streams whose committed events are removed at commit.
    cleared: std::collections::HashSet<String>,
}

impl Txn for MemTxn<'_> {
    fn tenant(&self) -> &Tenant {
        self.tenant
    }
    fn revision(&self) -> Revision {
        self.rev
    }
    fn now_ms(&self) -> i64 {
        self.now
    }
    fn lease_bounds(&self) -> LeaseBounds {
        self.bounds
    }
    fn as_dyn(&mut self) -> &mut dyn Txn {
        self
    }

    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Record>> {
        let k = (table.to_string(), key.to_string());
        if let Some(staged) = self.records.get(&k) {
            return Ok(staged.clone());
        }
        Ok(self.st.records.get(&k).cloned())
    }

    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>> {
        let mut merged: BTreeMap<String, Record> = scan(&self.st.records, table, prefix, after).into_iter().map(|r| (r.key.clone(), r.clone())).collect();
        for ((t, k), r) in &self.records {
            if t == table && k.starts_with(prefix) && after.is_none_or(|a| k.as_str() > a) {
                match r {
                    Some(r) => merged.insert(k.clone(), r.clone()),
                    None => merged.remove(k),
                };
            }
        }
        Ok(merged.into_values().take(limit).collect())
    }

    fn put_raw(&mut self, table: &str, key: &str, value: &[u8]) -> Result<()> {
        let r = Record { table: table.to_string(), key: key.to_string(), value: value.to_vec(), revision: self.rev };
        self.records.insert((table.to_string(), key.to_string()), Some(r));
        Ok(())
    }

    fn delete_raw(&mut self, table: &str, key: &str) -> Result<bool> {
        let existed = self.get_raw(table, key)?.is_some();
        self.records.insert((table.to_string(), key.to_string()), None);
        Ok(existed)
    }

    fn last_seq_raw(&mut self, stream: &str) -> Result<u64> {
        if let Some(s) = self.seqs.get(stream) {
            return Ok(*s);
        }
        Ok(self.st.streams.get(stream).map(|s| s.0).unwrap_or(0))
    }

    fn append_raw(&mut self, stream: &str, kind: &str, data: &[u8]) -> Result<u64> {
        let seq = self.last_seq_raw(stream)? + 1;
        self.seqs.insert(stream.to_string(), seq);
        let index = self.events.len() as u32;
        self.events.push(Event { revision: self.rev, index, stream: stream.to_string(), seq, kind: kind.to_string(), data: data.to_vec(), time_ms: self.now });
        Ok(seq)
    }

    fn clear_stream_raw(&mut self, stream: &str) -> Result<u64> {
        if !self.cleared.insert(stream.to_string()) {
            return Ok(0);
        }
        Ok(self.st.events.iter().filter(|e| e.stream == stream).count() as u64)
    }
}

/// The records of `table` whose key starts with `prefix` and is after `after`, in key order.
fn scan<'a>(records: &'a BTreeMap<(String, String), Record>, table: &str, prefix: &str, after: Option<&str>) -> Vec<&'a Record> {
    let start = match after {
        Some(a) if a > prefix => a,
        _ => prefix,
    };
    records
        .range((table.to_string(), start.to_string())..)
        .take_while(|((t, k), _)| t == table && k.starts_with(prefix))
        .filter(|((_, k), _)| after.is_none_or(|a| k.as_str() > a))
        .map(|(_, r)| r)
        .collect()
}

impl Store for MemoryStore {
    fn backend(&self) -> &'static str {
        "memory"
    }

    fn now_ms(&self) -> i64 {
        self.config.clock.now_ms()
    }

    fn hint(&self) -> &Hint {
        &self.hint
    }

    fn transact(&self, tenant: &Tenant, body: &mut dyn FnMut(&mut dyn Txn) -> Result<TxnEnd>) -> Result<Transacted> {
        let shared = self.tenant_or_new(tenant);
        let mut st = lock(&shared);
        let rev = st.head + 1;
        let mut txn = MemTxn {
            st: &st,
            tenant,
            rev,
            now: self.config.clock.now_ms(),
            bounds: self.config.lease,
            records: BTreeMap::new(),
            seqs: HashMap::new(),
            events: vec![],
            cleared: Default::default(),
        };
        let end = body(&mut txn)?;
        let output = match end {
            TxnEnd::Rollback(out) => return Ok(Transacted { revision: None, output: out }),
            TxnEnd::Commit(out) => out,
        };
        let MemTxn { records, seqs, events, cleared, .. } = txn;
        if !cleared.is_empty() {
            st.events.retain(|e| !cleared.contains(&e.stream));
        }
        for (k, r) in records {
            match r {
                Some(r) => st.records.insert(k, r),
                None => st.records.remove(&k),
            };
        }
        for (s, seq) in seqs {
            st.streams.entry(s).or_insert((0, 1)).0 = seq;
        }
        st.events.extend(events);
        st.head = rev;
        drop(st);
        self.hint.notify(tenant);
        Ok(Transacted { revision: Some(rev), output })
    }

    fn touch_lease(&self, tenant: &Tenant, name: &str, token: Revision, ttl: Option<std::time::Duration>) -> Result<crate::Lease> {
        let shared = self.tenant_or_new(tenant);
        let mut st = lock(&shared);
        let k = (crate::lease::LEASE_TABLE.to_string(), name.to_string());
        let stored = st.records.get(&k).map(|r| r.value.clone());
        let (l, v) = crate::lease::touched(name, stored.as_deref(), token, self.config.clock.now_ms(), &self.config.lease, ttl)?;
        // The value only: the record keeps its revision, and the tenant's head does not move.
        if let Some(r) = st.records.get_mut(&k) {
            r.value = v;
        }
        Ok(l)
    }

    fn amend(&self, tenant: &Tenant, table: &str, key: &str, f: &mut crate::Amendment<'_>) -> Result<bool> {
        crate::store::check_writable("table", table)?;
        crate::store::check_name("key", key)?;
        let shared = self.tenant_or_new(tenant);
        let mut st = lock(&shared);
        let k = (table.to_string(), key.to_string());
        let Some(v) = f(st.records.get(&k).map(|r| r.value.as_slice()))? else { return Ok(false) };
        let head = st.head;
        st.records.entry(k).and_modify(|r| r.value = v.clone()).or_insert_with(|| Record { table: table.to_string(), key: key.to_string(), value: v, revision: head });
        Ok(true)
    }

    fn head(&self, tenant: &Tenant) -> Result<Revision> {
        Ok(self.tenant(tenant).map(|s| lock(&s).head).unwrap_or(0))
    }

    fn oldest(&self, tenant: &Tenant) -> Result<Revision> {
        Ok(self.tenant(tenant).map(|s| lock(&s).oldest).unwrap_or(1))
    }

    fn read(&self, tenant: &Tenant, from: Revision, limit: usize) -> Result<Page> {
        check_limit(limit)?;
        let Some(shared) = self.tenant(tenant) else {
            read_start(from, 1)?;
            return Ok(Page { events: vec![], as_of: 0, next: from.max(1) });
        };
        let st = lock(&shared);
        let from = read_start(from, st.oldest)?;
        let start = st.events.partition_point(|e| e.revision < from);
        let mut events: Vec<Event> = st.events[start..].iter().take(limit).cloned().collect();
        if events.len() == limit {
            let last = events[events.len() - 1].revision;
            let more = st.events[start + limit..].iter().take_while(|e| e.revision == last).cloned();
            events.extend(more);
        }
        let next = if start + events.len() < st.events.len() { events.last().map(|e| e.revision + 1).unwrap_or(from) } else { from.max(st.head + 1) };
        Ok(Page { events, as_of: st.head, next })
    }

    fn read_stream(&self, tenant: &Tenant, stream: &str, from_seq: u64, limit: usize) -> Result<StreamPage> {
        check_name("stream", stream)?;
        check_limit(limit)?;
        let Some(shared) = self.tenant(tenant) else { return Ok(StreamPage { events: vec![], last_seq: 0, as_of: 0 }) };
        let st = lock(&shared);
        let (last_seq, oldest_seq) = st.streams.get(stream).copied().unwrap_or((0, 1));
        let from_seq = from_seq.max(1);
        if from_seq < oldest_seq {
            return Err(Error::Compacted { oldest: st.oldest, oldest_seq: Some(oldest_seq) });
        }
        let events = st.events.iter().filter(|e| e.stream == stream && e.seq >= from_seq).take(limit).cloned().collect();
        Ok(StreamPage { events, last_seq, as_of: st.head })
    }

    fn get(&self, tenant: &Tenant, table: &str, key: &str) -> Result<Option<Record>> {
        check_name("table", table)?;
        Ok(self.tenant(tenant).and_then(|s| lock(&s).records.get(&(table.to_string(), key.to_string())).cloned()))
    }

    fn scan(&self, tenant: &Tenant, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<RecordPage> {
        check_name("table", table)?;
        check_limit(limit)?;
        let Some(shared) = self.tenant(tenant) else { return Ok(RecordPage { records: vec![], as_of: 0 }) };
        let st = lock(&shared);
        let records = scan(&st.records, table, prefix, after).into_iter().take(limit).cloned().collect();
        Ok(RecordPage { records, as_of: st.head })
    }

    fn compact(&self, tenant: &Tenant, before: Revision) -> Result<Revision> {
        let shared = self.tenant_or_new(tenant);
        let mut st = lock(&shared);
        if before > st.head + 1 {
            return Err(Error::Invalid(format!("compact before {before}: the head is {}", st.head)));
        }
        if before <= st.oldest {
            return Ok(st.oldest);
        }
        let cut = st.events.partition_point(|e| e.revision < before);
        let dropped: Vec<Event> = st.events.drain(..cut).collect();
        for e in dropped {
            let s = st.streams.entry(e.stream).or_insert((0, 1));
            s.1 = s.1.max(e.seq + 1);
        }
        st.oldest = before;
        Ok(before)
    }

    fn tenants(&self) -> Result<Vec<Tenant>> {
        let map = self.tenants.read().unwrap_or_else(|e| e.into_inner());
        Ok(map.iter().filter(|(_, s)| lock(s).head > 0).map(|(t, _)| t.clone()).collect())
    }

    fn component_versions(&self) -> Result<Vec<(String, u32)>> {
        Ok(self.components.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (k.clone(), *v)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suite::Subject;

    fn make(config: StoreConfig) -> Subject {
        Subject::new(Arc::new(MemoryStore::new(config)))
    }

    crate::store_suite!(make);

    #[test]
    fn parallel_writers_and_cursor_readers() {
        crate::suite::parallel_writers_and_cursor_readers(&make);
    }

    #[test]
    fn components_have_their_own_versions() {
        let s = MemoryStore::new(StoreConfig::default());
        let ran = Arc::new(Mutex::new(vec![]));
        let r1 = ran.clone();
        let r2 = ran.clone();
        let board = Component::<MemoryStore>::new("board")
            .migration("one", move |_| {
                r1.lock().unwrap().push("board 1");
                Ok(())
            })
            .migration("two", move |_| {
                r2.lock().unwrap().push("board 2");
                Ok(())
            });
        assert_eq!(s.migrate(&board).unwrap(), Migrated { component: "board".into(), from: 0, to: 2 });
        assert_eq!(s.migrate(&board).unwrap(), Migrated { component: "board".into(), from: 2, to: 2 });
        assert_eq!(*ran.lock().unwrap(), vec!["board 1", "board 2"]);
        let other = Component::<MemoryStore>::new("inbox").migration("one", |_| Ok(()));
        s.migrate(&other).unwrap();
        assert_eq!(s.component_versions().unwrap(), vec![("board".to_string(), 2), ("inbox".to_string(), 1)]);
        let older = Component::<MemoryStore>::new("board").migration("one", |_| Ok(()));
        assert!(matches!(s.migrate(&older), Err(Error::NewerComponent { version: 2, known: 1, .. })));
    }
}
