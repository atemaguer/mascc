//! Hashes: git blob ids, SHA-1 of text, and JSON with sorted keys whose text matches
//! JavaScript's `JSON.stringify`, since its hash is stored (hook dedup keys).

use sha1::{Digest, Sha1};

/// Git blob object id (sha1 of "blob <len>\0<content>"); matches `git hash-object`.
pub use mascc_stig_core::home::blob_oid;

pub fn sha1_hex(text: &str) -> String {
    hex(&Sha1::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// JSON with sorted object keys (src/hash.ts stableJson): mascc-stig-core's.
pub use mascc_stig_core::json::stable_json;

/// `Number.prototype.toString()` (JSON.stringify writes non-finite numbers as `null`): mascc-stig-core's.
pub use mascc_stig_core::json::js_number;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blob_oid_of_known_content() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(blob_oid(b"hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
        assert_eq!(blob_oid(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    #[test]
    fn sha1_hex_of_text() {
        assert_eq!(sha1_hex("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn stable_json_sorts_keys_at_every_level() {
        let v = json!({"b": 1, "a": {"d": [3, {"z": null, "y": true}], "c": "x\"\n"}});
        assert_eq!(stable_json(&v), r#"{"a":{"c":"x\"\n","d":[3,{"y":true,"z":null}]},"b":1}"#);
    }

    #[test]
    fn numbers_as_javascript_writes_them() {
        for (x, s) in [
            (1.0, "1"),
            (-2.0, "-2"),
            (1.5, "1.5"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (1.5e-7, "1.5e-7"),
            (0.000001, "0.000001"),
            (123.456, "123.456"),
            (-0.0, "0"),
        ] {
            assert_eq!(js_number(x), s, "{x}");
        }
        assert_eq!(stable_json(&json!({"n": 2.0})), r#"{"n":2}"#);
    }
}
