//! Ids (spec/board.md §2.11): opaque, unique within the tenant, collision-free when made concurrently on different
//! servers. An id is a ULID: 48 bits of the store's clock (ms) and 80 random bits, in Crockford base32 (26 characters).

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A new id at time `now_ms`.
pub fn new_id(now_ms: i64) -> String {
    let mut rnd = [0u8; 10];
    getrandom::getrandom(&mut rnd).expect("the system's random source");
    let mut v: u128 = (now_ms.max(0) as u128 & ((1 << 48) - 1)) << 80;
    for (i, b) in rnd.iter().enumerate() {
        v |= (*b as u128) << (8 * (9 - i));
    }
    let mut out = [0u8; 26];
    for (i, c) in out.iter_mut().enumerate() {
        let shift = 5 * (25 - i);
        *c = ALPHABET[((v >> shift) & 31) as usize];
    }
    String::from_utf8(out.to_vec()).expect("ascii")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_time_ordered() {
        let a = new_id(1_000);
        let b = new_id(2_000);
        assert!(a < b);
        assert!(a.len() == 26 && a.bytes().all(|b| ALPHABET.contains(&b)));
        let many: std::collections::HashSet<String> = (0..1000).map(|_| new_id(5)).collect();
        assert_eq!(many.len(), 1000);
    }
}
