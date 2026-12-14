//! Transaction leases through the SDK. Renewal, expiry and prepared work that doesn't expire are
//! tested with MASCC_NOW in the conformance suite (crates/conformance/tests/lease.rs).

mod common;

use common::Repo;
use mascc_stig_sdk::*;
use serde_json::json;

fn wall() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

#[test]
fn revision_advances_with_each_call_observations_renew_the_lease_invalidations_carry_as_of() {
    let r = Repo::new(&[], &["a", "b"]);
    let m = open(&r.main, OpenOptions { policy: Some(json!({ "lease": { "ttl": "1h" } })), ..Default::default() }).unwrap();
    let txn = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    assert_eq!(txn.lease().unwrap(), None, "nothing open before the first observation");
    let r0 = m.revision().unwrap();
    txn.observe(ReadObservation::new("README.md")).unwrap();
    let r1 = m.revision().unwrap();
    assert!(r1 > r0);
    let lease = txn.lease().unwrap().expect("a lease");
    assert_eq!(lease.state, LeaseState::Active);
    let expires = lease.expires_at.unwrap();
    assert!(expires > wall() + 55 * 60_000 && expires <= wall() + 60 * 60_000, "{expires}");
    let renewed = lease.renewed_at.unwrap();
    assert!(renewed > r0 && renewed <= r1, "{renewed} in ({r0}, {r1}]");
    let ws = txn.invalidations().unwrap();
    assert_eq!(ws.as_of, Some(m.revision().unwrap()));
    assert!(ws.is_empty(), "still a plain list");
    assert_eq!(serde_json::to_value(&ws).unwrap(), json!({ "warnings": [], "more": 0, "asOf": ws.as_of }));
    m.close().unwrap();
}
