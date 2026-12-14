//! A measurement, not a check (ignored by default): the cost of the filter indexes' backfill (src/filter.rs), the
//! writes on a board written before the indexes existed. It posts `MASCC_BACKFILL_ITEMS` items (default 10000, each
//! with two labels and a ref), removes every index record and the marker (the board as an older build left it), then
//! times the posts that index it, one step each, until it is indexed, and a post after.
//!
//! On Postgres when `MASCC_TEST_POSTGRES_URL` is set (and the feature `postgres`), else on SQLite:
//!
//! ```text
//! MASCC_TEST_POSTGRES_URL=postgres://... cargo test --release -p mascc-board --features postgres --test backfill -- --ignored --nocapture
//! ```

use mascc_board::*;
use mascc_kernel::{Store, StoreExt};
use std::sync::Arc;
use std::time::Instant;

const IX_TABLES: &[&str] = &["board.ix.label", "board.ix.ref", "board.ix.author", "board.ix"];

/// The board, what must live as long as it (its directory or schema), and the backend's name.
fn board() -> (Board, Box<dyn std::any::Any>, &'static str) {
    #[cfg(feature = "postgres")]
    if let Some(url) = mascc_kernel::postgres::testing::url() {
        let schema = mascc_kernel::postgres::testing::TestSchema::new(&url);
        let s = Board::postgres_store(&schema.url(), Default::default(), Default::default()).unwrap();
        return (Board::open(s, BoardConfig::local()).unwrap(), Box::new(schema), "postgres");
    }
    let dir = tempfile::tempdir().unwrap();
    let b = Board::open_sqlite(&dir.path().join("board.db"), BoardConfig::local()).unwrap();
    (b, Box::new(dir), "sqlite")
}

/// Every record of the index tables: (count, bytes of keys and values).
fn index_size(s: &dyn Store, b: &Board) -> (usize, usize) {
    let (mut n, mut bytes) = (0, 0);
    for t in IX_TABLES {
        let mut after: Option<String> = None;
        loop {
            let page = s.scan(b.tenant(), t, "", after.as_deref(), 1000).unwrap();
            for r in &page.records {
                n += 1;
                bytes += r.key.len() + r.value.len();
            }
            match page.records.last() {
                Some(r) if page.records.len() == 1000 => after = Some(r.key.clone()),
                _ => break,
            }
        }
    }
    (n, bytes)
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn backfill_of_a_large_board() {
    let n: usize = std::env::var("MASCC_BACKFILL_ITEMS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let (b, _guard, backend) = board();
    let s: Arc<dyn Store> = b.store().clone();
    let ada = Caller::person("ada");
    let post = |i: usize| {
        let mut p = Post::new(if i.is_multiple_of(2) { "dev" } else { "ops" }, format!("item {i}"));
        p.labels = [("epic".to_string(), format!("e{}", i % 50)), ("sync.slack".to_string(), format!("C1:{i}.1"))].into_iter().collect();
        p.refs = vec![Ref { kind: "commit".into(), value: format!("{i:040x}"), repo: None }];
        b.post(&ada, &p, &WriteOptions::default()).unwrap();
    };
    let t = Instant::now();
    let mut block = Instant::now();
    for i in 0..n {
        post(i);
        if (i + 1).is_multiple_of(1000) {
            eprintln!("{backend}: items {}..{}: {:?} a post", i + 1 - 1000, i + 1, block.elapsed() / 1000);
            block = Instant::now();
        }
    }
    eprintln!("{backend}: posted {n} items in {:?}", t.elapsed());
    let (records, _) = index_size(&*s, &b);
    // Back to a board of an older build: no index record, no marker.
    s.write_with(b.tenant(), &mascc_kernel::WriteOptions::default(), |txn| {
        for t in IX_TABLES {
            loop {
                let page = txn.scan_raw(t, "", None, 1000)?;
                if page.is_empty() {
                    break;
                }
                for r in page {
                    txn.delete_raw(t, &r.key)?;
                }
            }
        }
        Ok(vec![])
    })
    .unwrap();
    assert_eq!(index_size(&*s, &b), (0, 0));
    // The writes after: each indexes one step of the board, until the marker says it is done.
    let marked = || !s.scan(b.tenant(), "board.ix", "", None, 1).unwrap().records.is_empty();
    let (mut writes, mut slowest, mut last) = (0, std::time::Duration::ZERO, (0, 0));
    let all = Instant::now();
    while !marked() {
        let t = Instant::now();
        post(n + writes);
        let took = t.elapsed();
        let size = index_size(&*s, &b);
        writes += 1;
        if took > slowest {
            slowest = took;
        }
        eprintln!("{backend}: backfill write {writes}: {took:?}, {} index records ({} bytes) more", size.0 - last.0, size.1 - last.1);
        last = size;
        assert!(writes <= n + 1, "the backfill ends");
    }
    let t = Instant::now();
    post(n + writes);
    let next = t.elapsed();
    let (after, after_bytes) = index_size(&*s, &b);
    assert!(after > records, "the board is indexed: {after} records");
    eprintln!(
        "{backend}: backfill of {n} items ({records} index records, {:.1} MiB of keys and values): {writes} writes, the slowest {slowest:?}, {:?} in all with the measuring; a write after it {next:?}",
        after_bytes as f64 / (1024.0 * 1024.0),
        all.elapsed()
    );
}
