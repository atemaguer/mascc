//! Typed data and schemas (spec/board.md §3.6): JSON Schemas registered as `name@version`, immutable once registered,
//! limited to a subset of draft 2020-12 so that a document means the same on every backend, and checked on every
//! write in the write's transaction.

use crate::access::Caller;
use crate::error::{BoardError, Result};
use crate::model::{DataBlock, Schema};
use crate::store::{get_json, num, scan_json, Header, Idem, Outcome, Rd, SCHEMA};
use crate::Board;
use mascc_identity::Verb;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

pub const MAX_BLOCKS: usize = 8;
pub const MAX_BLOCK_BYTES: usize = 64 * 1024;
pub const MAX_SCHEMA_NAME: usize = 128;

/// The keywords a schema may use (§3.6 "The subset"), with the core and annotation keywords that carry no
/// validation of their own.
const KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "patternProperties",
    "items",
    "prefixItems",
    "minItems",
    "maxItems",
    "enum",
    "const",
    "anyOf",
    "oneOf",
    "allOf",
    "$ref",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "pattern",
    "$defs",
    // Annotations, never checked.
    "$schema",
    "$comment",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "format",
];

fn name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && s.len() <= MAX_SCHEMA_NAME
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'/' | b'-'))
}

/// Check that `v`, a schema at JSON pointer `at`, uses only the subset.
fn check_subset(v: &Value, at: &str) -> Result<()> {
    let obj = match v {
        Value::Bool(_) => return Ok(()),
        Value::Object(o) => o,
        _ => return Err(BoardError::invalid("schema-keyword", format!("{at}: a schema is an object or a boolean"))),
    };
    for (k, sub) in obj {
        let here = format!("{at}/{k}");
        if !KEYWORDS.contains(&k.as_str()) {
            return Err(BoardError::invalid("schema-keyword", format!("{here}: the keyword {k:?} is not in the board's subset of JSON Schema (spec/board.md §3.6)")));
        }
        match k.as_str() {
            "properties" | "patternProperties" | "$defs" => {
                let m = sub.as_object().ok_or_else(|| BoardError::invalid("schema-keyword", format!("{here}: an object of schemas")))?;
                for (name, s) in m {
                    check_subset(s, &format!("{here}/{name}"))?;
                }
            }
            "additionalProperties" | "items" => check_subset(sub, &here)?,
            "prefixItems" | "anyOf" | "oneOf" | "allOf" => {
                let a = sub.as_array().ok_or_else(|| BoardError::invalid("schema-keyword", format!("{here}: an array of schemas")))?;
                for (i, s) in a.iter().enumerate() {
                    check_subset(s, &format!("{here}/{i}"))?;
                }
            }
            "$ref" => {
                if !sub.as_str().is_some_and(|r| r.starts_with('#')) {
                    return Err(BoardError::invalid("schema-keyword", format!("{here}: a $ref refers within the document (#...)")));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn compile(doc: &Value) -> Result<jsonschema::Validator> {
    // `$schema` is an annotation here (§3.6): every document is read as draft 2020-12, whatever it names.
    let doc = match doc {
        Value::Object(o) if o.contains_key("$schema") => {
            let mut o = o.clone();
            o.remove("$schema");
            &Value::Object(o)
        }
        _ => doc,
    };
    jsonschema::draft202012::options()
        .should_validate_formats(false)
        .build(doc)
        .map_err(|e| BoardError::invalid("schema-keyword", format!("the schema does not compile: {e}")))
}

#[derive(Serialize)]
struct RegisterRequest<'a> {
    name: &'a str,
    version: u32,
    document: &'a Value,
}

impl Board {
    fn schema_key(&self, name: &str, version: u32) -> String {
        self.key(&[name, &num(version as u64)])
    }

    /// Register a schema as `name@version` (`RegisterSchema`; needs `manage` on the board). Registering the same
    /// document again is a no-op; another document under the same name and version fails with `schema-immutable`.
    pub fn register_schema(&self, caller: &Caller, name: &str, version: u32, document: Value, idempotency_key: Option<&str>) -> Result<(Schema, Header)> {
        if !name_ok(name) {
            return Err(BoardError::field(format!("schema name {name:?}: [a-z0-9][a-z0-9._/-]*, at most 128 bytes")));
        }
        if version == 0 {
            return Err(BoardError::field("schema version: a positive integer"));
        }
        if name.starts_with("mascc.") {
            return Err(BoardError::invalid("reserved-schema", format!("schema name {name:?}: the mascc. prefix is reserved for the board's own schemas")));
        }
        check_subset(&document, "")?;
        compile(&document)?;
        let idem = idempotency_key.map(|k| Idem { key: k.to_string(), digest: crate::store::digest("register_schema", &RegisterRequest { name, version, document: &document }) });
        self.write(caller, idem, |ctx| {
            let key = self.schema_key(name, version);
            let existing = get_json::<Schema>(ctx, SCHEMA, &key)?;
            // Registering again what is registered, identically, changes nothing and tells nothing GetSchema does not:
            // `read` is enough (a service that registers its own schemas at every start needs no `manage` for it).
            // Anything else needs `manage`, checked before the conflict is told.
            match &existing {
                Some(e) if e.document == document => {
                    self.check(ctx, caller, None, Verb::Read)?;
                    return Ok(Outcome::Unchanged(e.clone()));
                }
                _ => self.check(ctx, caller, None, Verb::Manage)?,
            }
            if existing.is_some() {
                return Err(BoardError::conflict("schema-immutable", format!("{name}@{version} is registered with another document: register a new version")));
            }
            let s = Schema { name: name.to_string(), version, document: document.clone(), revision: ctx.revision() };
            ctx.put(SCHEMA, &key, &s)?;
            ctx.emit(crate::events::types::SCHEMA_REGISTERED, Some(&format!("schema/{name}@{version}")), None, None, None, serde_json::json!({ "name": name, "version": version }))?;
            Ok(Outcome::Changed(s))
        })
    }

    /// A registered schema (`GetSchema`; needs `read` on the board).
    pub fn get_schema(&self, caller: &Caller, name: &str, version: u32) -> Result<Schema> {
        let (s, _) = self
            .snapshot(|rd| {
                self.check(rd, caller, None, Verb::Read)?;
                get_json::<Schema>(rd, SCHEMA, &self.schema_key(name, version))?.ok_or_else(|| BoardError::not_found("schema", format!("no schema {name}@{version}")))
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok(s)
    }

    /// Every registered schema, by name then version (`ListSchemas`).
    pub fn list_schemas(&self, caller: &Caller) -> Result<Vec<Schema>> {
        let (s, _) = self
            .snapshot(|rd| {
                self.check(rd, caller, None, Verb::Read)?;
                Ok(scan_json::<Schema>(rd, SCHEMA, &self.prefix(&[]))?.into_iter().map(|(_, s)| s).collect())
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok(s)
    }

    fn validator(&self, rd: &mut dyn Rd, name: &str, version: u32) -> Result<Arc<jsonschema::Validator>> {
        // Read in the write's transaction every time: the board may have been deleted and the name registered again
        // with another document (§2.12), on this server or another; the revision it was registered at tells them apart.
        let s = get_json::<Schema>(rd, SCHEMA, &self.schema_key(name, version))?
            .ok_or_else(|| BoardError::invalid("schema-unknown", format!("the data block names {name}@{version}, which is not registered")))?;
        let k = (name.to_string(), version);
        if let Some((rev, v)) = self.inner.validators.lock().unwrap_or_else(|e| e.into_inner()).get(&k) {
            if *rev == s.revision {
                return Ok(v.clone());
            }
        }
        let v = Arc::new(compile(&s.document).map_err(|e| BoardError::internal(format!("registered schema {name}@{version}: {e}")))?);
        self.inner.validators.lock().unwrap_or_else(|e| e.into_inner()).insert(k, (s.revision, v.clone()));
        Ok(v)
    }

    /// Check data blocks (limits, then each against its schema), as read in the write's transaction.
    pub(crate) fn check_blocks(&self, rd: &mut dyn Rd, blocks: &[DataBlock]) -> Result<()> {
        if blocks.len() > MAX_BLOCKS {
            return Err(BoardError::too_large(format!("data: {} blocks, at most {MAX_BLOCKS}", blocks.len())));
        }
        let mut seen = HashSet::new();
        for (i, b) in blocks.iter().enumerate() {
            if !seen.insert(b.schema.as_str()) {
                return Err(BoardError::field(format!("data[{i}]: a second block of schema {}; at most one per schema name", b.schema)));
            }
            let size = serde_json::to_vec(&b.data).map(|v| v.len()).unwrap_or(0);
            if size > MAX_BLOCK_BYTES {
                return Err(BoardError::too_large(format!("data[{i}] ({}@{}): {size} bytes of JSON, at most {MAX_BLOCK_BYTES}", b.schema, b.version)));
            }
            let v = self.validator(rd, &b.schema, b.version)?;
            let first = v.iter_errors(&b.data).next().map(|e| (e.instance_path().to_string(), e.kind().keyword().to_string(), e.to_string()));
            if let Some((pointer, keyword, e)) = first {
                let pointer = if pointer.is_empty() { "/".to_string() } else { pointer };
                return Err(BoardError::invalid(
                    "schema-mismatch",
                    format!("data[{i}] does not match {}@{}: at {pointer}, keyword {keyword}: {e}", b.schema, b.version),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_subset() {
        let ok = json!({"type": "object", "properties": {"a": {"type": "integer", "minimum": 0}, "b": {"$ref": "#/$defs/s"}},
                        "required": ["a"], "additionalProperties": false, "$defs": {"s": {"type": "string", "pattern": "^x"}}});
        check_subset(&ok, "").unwrap();
        compile(&ok).unwrap();
        let annotated = json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": "string", "format": "email", "maxLength": 3});
        check_subset(&annotated, "").unwrap();
        let v = compile(&annotated).unwrap();
        assert!(v.is_valid(&json!("a@b")) && v.is_valid(&json!("abc")), "format is never checked");
        assert!(!v.is_valid(&json!("abcd")), "maxLength is");
        for bad in [json!({"$id": "x"}), json!({"$anchor": "a"}), json!({"properties": {"a": {"uniqueItems": true}}}), json!({"$ref": "https://x/y"}), json!({"anyOf": [{"not": {}}]}), json!(3)] {
            let e = check_subset(&bad, "").unwrap_err();
            assert!(e.is(crate::Code::Invalid, "schema-keyword"), "{bad}: {e}");
        }
        assert!(name_ok("acme.test-run/v") && !name_ok("Acme") && !name_ok(""));
    }
}
