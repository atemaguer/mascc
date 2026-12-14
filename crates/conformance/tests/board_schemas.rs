//! The board: typed data and schemas (spec/board.md §3.6, §2.9). Every test skips while `mascc board serve` is not
//! built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use serde_json::{json, Value};

fn commit_schema() -> Value {
    json!({
        "type": "object",
        "required": ["sha"],
        "properties": {
            "sha": {"type": "string", "pattern": "^[0-9a-f]{7,40}$"},
            "files": {"type": "integer", "minimum": 0}
        },
        "additionalProperties": false
    })
}

fn post_block(me: &Board, blocks: Vec<pb::DataBlock>) -> Result<pb::PostResponse, Fail> {
    me.post("dev", pb::ItemDraft { data: blocks, ..note("with data") })
}

/// board.md §3.6, §8.2: a schema is registered as `name@version` (one `schema.registered`), read back whole by
/// `GetSchema` (no version: the highest), and listed without its document by `ListSchemas`.
#[test]
fn register_get_and_list() {
    let b = board_or_skip!();
    let me = b.person();
    let cursor = me.now().cursor;
    let r = me.register_schema("x.commit", 1, commit_schema()).expect("register");
    assert!(!r.existed);
    assert_eq!(types_of(&me.events_after(&cursor)), vec![ev::SCHEMA_REGISTERED.to_string()]);
    let mut v2 = commit_schema();
    v2["required"] = json!(["sha", "files"]);
    me.register_schema("x.commit", 2, v2.clone()).expect("register v2");
    me.register_schema("y.other", 1, json!({"type": "string"})).expect("register");
    let get = |version: Option<i32>| {
        let req = pb::GetSchemaRequest { name: "x.commit".into(), version };
        me.ok("GetSchema", |mut c| async move { c.get_schema(req).await }).schema.expect("a schema")
    };
    // A document travels as a Struct, whose numbers are doubles (§10.1): compare it with the document as sent.
    let sent = |v: &Value| struct_json(&json_struct(v));
    let s1 = get(Some(1));
    assert_eq!(struct_json(s1.document.as_ref().expect("its document")), sent(&commit_schema()));
    let latest = get(None);
    assert_eq!(latest.version, 2, "no version: the highest");
    assert_eq!(struct_json(latest.document.as_ref().expect("its document")), sent(&v2));
    let req = pb::ListSchemasRequest { prefix: "x.".into() };
    let list = me.ok("ListSchemas", |mut c| async move { c.list_schemas(req).await }).schemas;
    let mut names: Vec<(String, i32)> = list.iter().map(|s| (s.name.clone(), s.version)).collect();
    names.sort();
    assert_eq!(names, vec![("x.commit".to_string(), 1), ("x.commit".to_string(), 2)]);
    assert!(list.iter().all(|s| s.document.as_ref().is_none_or(|d| d.fields.is_empty())), "listed without documents");
    let req = pb::GetSchemaRequest { name: "x.nothing".into(), version: None };
    assert_fails(me.call(|mut c| async move { c.get_schema(req).await }), "not-found", "schema");
}

/// board.md §3.6: `name@version` is immutable: the same document again (compared after parsing: key order does not
/// matter) is a no-op; another document fails `conflict` reason `schema-immutable`.
#[test]
fn a_registered_schema_is_immutable() {
    let b = board_or_skip!();
    let me = b.person();
    me.register_schema("x.commit", 1, commit_schema()).expect("register");
    let before = me.now();
    // The same document with its keys in another order.
    let reordered: Value = serde_json::from_str(
        r#"{"additionalProperties": false, "properties": {"files": {"minimum": 0, "type": "integer"}, "sha": {"pattern": "^[0-9a-f]{7,40}$", "type": "string"}}, "required": ["sha"], "type": "object"}"#,
    )
    .expect("json");
    let again = me.register_schema("x.commit", 1, reordered).expect("the same document again");
    assert!(again.existed, "{again:?}");
    assert!(me.events_after(&before.cursor).is_empty(), "a no-op appends nothing");
    let mut other = commit_schema();
    other["required"] = json!([]);
    assert_fails(me.register_schema("x.commit", 1, other.clone()), "conflict", "schema-immutable");
    assert!(me.register_schema("x.commit", 2, other).is_ok(), "a new version instead");
}

/// board.md §3.6, §10.4: registering a schema already registered with the same document needs `read` only (a service
/// that registers its own schemas at every start needs no `manage` for it); a new schema, or another document for a
/// registered one, needs `manage`, refused before the conflict is told.
#[test]
fn registering_the_same_schema_again_needs_read_only() {
    let b = board_or_skip!();
    let me = b.person();
    let p = me.actor().principal;
    let grant = |profile: &str, verbs: &[&str]| pb::Grant { principal: p.clone(), profile: profile.into(), pattern: "*".into(), verbs: verbs.iter().map(|v| v.to_string()).collect(), ..Default::default() };
    me.put_grant(grant("", &["read", "post", "label", "claim", "assign", "sync", "manage"])).expect("the person keeps manage");
    me.put_grant(grant("fx", &["read", "post"])).expect("fx: no manage");
    me.put_grant(grant("gx", &["post"])).expect("gx: not even read");
    me.register_schema("x.commit", 1, commit_schema()).expect("register");
    let fx = b.agent("fx");
    let before = me.now();
    let again = fx.register_schema("x.commit", 1, commit_schema()).expect("the same document again, with read");
    assert!(again.existed, "{again:?}");
    assert!(me.events_after(&before.cursor).is_empty(), "a no-op appends nothing");
    let mut other = commit_schema();
    other["required"] = json!([]);
    assert_fails(fx.register_schema("x.commit", 1, other.clone()), "forbidden", "manage");
    assert_fails(fx.register_schema("x.commit", 2, other), "forbidden", "manage");
    assert_fails(b.agent("gx").register_schema("x.commit", 1, commit_schema()), "forbidden", "read");
}

/// board.md §3.6: a name is `[a-z0-9][a-z0-9._/-]*` of at most 128 bytes, a version a positive integer; the `mascc.`
/// prefix is the board's own (`invalid` reason `reserved-schema`).
#[test]
fn schema_names_and_versions_are_checked() {
    let b = board_or_skip!();
    let me = b.person();
    let doc = json!({"type": "object"});
    assert!(me.register_schema(&format!("a/{}", "b".repeat(126)), 1, doc.clone()).is_ok(), "128 bytes");
    for (name, version) in [("X.commit", 1), ("-x", 1), ("", 1), ("x", 0), ("x", -1)] {
        assert_fails(me.register_schema(name, version, doc.clone()), "invalid", "");
    }
    assert_fails(me.register_schema(&"b".repeat(129), 1, doc.clone()), "invalid", "");
    let before = me.now();
    assert_fails(me.register_schema("mascc.mine", 1, doc), "invalid", "reserved-schema");
    assert_eq!(me.now().revision, before.revision, "nothing written");
}

/// board.md §3.6: a schema with a keyword outside the supported subset is refused at registration (`invalid` reason
/// `schema-keyword`), so that a document means the same on every backend; one with every keyword of the subset
/// registers.
#[test]
fn keywords_outside_the_subset_are_refused() {
    let b = board_or_skip!();
    let me = b.person();
    let all = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$comment": "annotations are never checked",
        "title": "every keyword of the subset",
        "description": "annotations are allowed",
        "examples": [{"a": "x"}],
        "deprecated": false,
        "$defs": {"name": {"type": "string", "minLength": 1, "maxLength": 64, "pattern": "^[a-z]", "format": "hostname", "default": "a"}},
        "type": "object",
        "required": ["a"],
        "properties": {
            "a": {"$ref": "#/$defs/name"},
            "n": {"type": "number", "minimum": 0, "maximum": 10},
            "e": {"enum": ["x", "y"]},
            "c": {"const": 1},
            "l": {"type": "array", "prefixItems": [{"type": "string"}], "items": {"type": "integer"}, "minItems": 1, "maxItems": 3},
            "u": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            "o": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
            "w": {"allOf": [{"type": "string"}, {"minLength": 2}]},
            "r": {"type": "string", "readOnly": true, "writeOnly": false}
        },
        "patternProperties": {"^x-": {"type": "string"}},
        "additionalProperties": false
    });
    assert!(me.register_schema("x.all", 1, all).is_ok(), "the subset registers");
    for (i, doc) in [
        json!({"type": "number", "multipleOf": 2}),
        json!({"type": "object", "propertyNames": {"pattern": "^a"}}),
        json!({"type": "object", "dependentRequired": {"a": ["b"]}}),
        json!({"type": "array", "uniqueItems": true}),
        json!({"if": {"type": "string"}, "then": {"minLength": 1}}),
        json!({"type": "object", "properties": {"deep": {"not": {"type": "string"}}}}),
        json!({"$id": "https://example.com/s", "type": "object"}),
        json!({"$defs": {"a": {"$anchor": "a", "type": "string"}}}),
    ]
    .into_iter()
    .enumerate()
    {
        assert_fails(me.register_schema(&format!("x.bad{i}"), 1, doc), "invalid", "schema-keyword");
    }
}

/// board.md §3.6: every block of a write is checked against its schema in the write: an unknown schema fails
/// `invalid` reason `schema-unknown`, a block that does not validate `schema-mismatch` with the first failing JSON
/// pointer and keyword in the message; nothing of the write is applied.
#[test]
fn blocks_are_checked_on_write() {
    let b = board_or_skip!();
    let me = b.person();
    me.register_schema("x.commit", 1, commit_schema()).expect("register");
    let ok = post_block(&me, vec![block("x.commit", 1, json!({"sha": "abc1234", "files": 2}))]).expect("a valid block");
    let item = ok.item.expect("item");
    assert_eq!(item.data.len(), 1);
    assert_eq!(value_json(item.data[0].data.as_ref().expect("data")), json!({"sha": "abc1234", "files": 2.0}));
    me.register_schema("y.note", 1, json!({"type": "object"})).expect("register");
    let before = me.now();
    assert_fails(post_block(&me, vec![block("x.nothing", 1, json!({}))]), "invalid", "schema-unknown");
    assert_fails(post_block(&me, vec![block("x.commit", 2, json!({"sha": "abc1234"}))]), "invalid", "schema-unknown");
    let f = assert_fails(post_block(&me, vec![block("x.commit", 1, json!({"sha": "NOT-HEX"}))]), "invalid", "schema-mismatch");
    assert!(f.error.message.contains("/sha") && f.error.message.contains("pattern"), "the message names the pointer and the keyword: {:?}", f.error.message);
    let f = assert_fails(post_block(&me, vec![block("x.commit", 1, json!({"sha": "abc1234", "extra": 1}))]), "invalid", "schema-mismatch");
    assert!(f.error.message.contains("additionalProperties") || f.error.message.contains("/extra"), "{:?}", f.error.message);
    // A valid block beside an invalid one: nothing of the write is applied.
    assert_fails(post_block(&me, vec![block("y.note", 1, json!({})), block("x.commit", 1, json!({}))]), "invalid", "schema-mismatch");
    assert_eq!(me.now().revision, before.revision, "nothing written");
    assert_eq!(me.channel_items("dev").len(), 1);
}

/// board.md §3.6: the check holds on every write that carries data: an edit, a task, a task's result.
#[test]
fn blocks_are_checked_on_every_write() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    me.register_schema("x.commit", 1, commit_schema()).expect("register");
    let bad = || vec![block("x.commit", 1, json!({"sha": 7}))];
    let it = me.say("dev", "x");
    let edit = pb::EditRequest { item: it.id.clone(), data: bad(), replace_data: true, ..Default::default() };
    assert_fails(me.edit(edit), "invalid", "schema-mismatch");
    let d = pb::TaskDraft { data: bad(), ..task_draft("t") };
    assert_fails(me.create_task("dev", d), "invalid", "schema-mismatch");
    let t = me.new_task("dev", "t", &[]);
    let req =
        pb::CompleteTaskRequest { task: t.id.clone(), result: Some(pb::TaskResult { text: "x".into(), data: bad(), refs: vec![] }), ..Default::default() };
    assert_fails(me.call(|mut c| async move { c.complete_task(req).await }), "invalid", "schema-mismatch");
    assert_eq!(state_of(&me.task(&t.id)), State::Open, "nothing applied");
}

/// board.md §3.6, §4.3: at most one block per schema name, at most 8 blocks (a 9th: `too-large`), each at most 64 KiB
/// as JSON.
#[test]
fn block_limits() {
    let b = board_or_skip!();
    let me = b.person();
    for i in 0..9 {
        me.register_schema(&format!("x.s{i}"), 1, json!({"type": "object"})).expect("register");
    }
    me.register_schema("x.s0", 2, json!({"type": "object"})).expect("register");
    let eight: Vec<pb::DataBlock> = (0..8).map(|i| block(&format!("x.s{i}"), 1, json!({}))).collect();
    assert!(post_block(&me, eight.clone()).is_ok(), "8 blocks");
    let mut nine = eight.clone();
    nine.push(block("x.s8", 1, json!({})));
    assert_fails(post_block(&me, nine), "invalid", "too-large");
    let two = vec![block("x.s0", 1, json!({})), block("x.s0", 2, json!({}))];
    assert_eq!(post_block(&me, two).expect_err("two blocks of one schema name").code(), "invalid");
    let big = vec![block("x.s1", 1, json!({"s": "x".repeat(64 * 1024)}))];
    assert_fails(post_block(&me, big), "invalid", "too-large");
}

/// board.md §3.6 (the subset's meaning): what a second validator gets wrong. Numbers travel as JSON numbers, so an
/// integral number is an `integer`; `pattern` is not anchored; `minLength` counts characters, not bytes; `oneOf` means
/// exactly one; `maxLength` counts characters too; `format` is an annotation, never checked; `$ref` resolves within
/// the document; `prefixItems` with `items: false` closes the tuple;
/// `additionalProperties` does not apply to properties `patternProperties` matched; `minimum` and `maximum` are
/// inclusive.
#[test]
fn the_subset_means_what_draft_2020_12_says() {
    let b = board_or_skip!();
    let me = b.person();
    let cases: Vec<(Value, Vec<Value>, Vec<Value>)> = vec![
        (json!({"type": "integer"}), vec![json!(3), json!(3.0), json!(-0)], vec![json!(3.5), json!("3")]),
        (json!({"type": "string", "pattern": "b"}), vec![json!("abc")], vec![json!("xyz")]),
        (json!({"type": "string", "minLength": 2}), vec![json!("éé")], vec![json!("é")]),
        (json!({"type": "string", "maxLength": 2}), vec![json!("éé")], vec![json!("ééé")]),
        (json!({"type": "string", "format": "email"}), vec![json!("not an email"), json!("a@b.c")], vec![json!(1)]),
        (json!({"oneOf": [{"type": "number"}, {"type": "integer"}]}), vec![json!(1.5)], vec![json!(1)]),
        (json!({"$defs": {"p": {"type": "string"}}, "type": "array", "items": {"$ref": "#/properties/v/$defs/p"}}), vec![json!(["a"])], vec![json!([1])]),
        (json!({"type": "array", "prefixItems": [{"type": "string"}], "items": false}), vec![json!(["a"]), json!([])], vec![json!(["a", "b"])]),
        (
            json!({"type": "object", "patternProperties": {"^x-": {"type": "string"}}, "additionalProperties": false}),
            vec![json!({"x-a": "s"})],
            vec![json!({"y": "s"}), json!({"x-a": 1})],
        ),
        (json!({"type": "number", "minimum": 1, "maximum": 2}), vec![json!(1), json!(2)], vec![json!(0.999), json!(2.001)]),
        (json!({"enum": [1, "a", null]}), vec![json!(1.0), json!(null)], vec![json!("b")]),
        (json!({"const": {"a": [1, 2]}}), vec![json!({"a": [1, 2]})], vec![json!({"a": [2, 1]})]),
        (json!({"type": "array", "minItems": 1, "maxItems": 2}), vec![json!([1]), json!([1, 2])], vec![json!([]), json!([1, 2, 3])]),
        (json!({"anyOf": [{"type": "string"}, {"type": "null"}]}), vec![json!(null), json!("s")], vec![json!(1)]),
        (json!({"allOf": [{"type": "string"}, {"minLength": 2}]}), vec![json!("ab")], vec![json!("a")]),
    ];
    for (i, (schema, good, bad)) in cases.into_iter().enumerate() {
        let name = format!("x.case{i}");
        me.register_schema(&name, 1, json!({"type": "object", "properties": {"v": schema}, "required": ["v"]}))
            .unwrap_or_else(|e| panic!("register {name}: {e:?}"));
        for v in good {
            let r = post_block(&me, vec![block(&name, 1, json!({"v": v}))]);
            assert!(r.is_ok(), "{name}: {v} validates: {r:?}");
        }
        for v in bad {
            assert_fails(post_block(&me, vec![block(&name, 1, json!({"v": v}))]), "invalid", "schema-mismatch");
        }
    }
}

/// board.md §8.2: an event's `dataschema` is `<name>@<version>` when its body carries exactly one block of typed data,
/// and empty with several (or none).
#[test]
fn dataschema_names_the_one_block() {
    let b = board_or_skip!();
    let me = b.person();
    me.register_schema("x.a", 3, json!({"type": "object"})).expect("register");
    me.register_schema("x.b", 1, json!({"type": "object"})).expect("register");
    let cursor = me.now().cursor;
    let one = post_block(&me, vec![block("x.a", 3, json!({}))]).expect("one block").item.expect("item");
    let two = post_block(&me, vec![block("x.a", 3, json!({})), block("x.b", 1, json!({}))]).expect("two blocks").item.expect("item");
    let none = me.say("dev", "no data");
    let events = me.events_after(&cursor);
    let schema_of = |id: &str| {
        events.iter().find(|e| e.r#type == ev::ITEM_POSTED && e.subject == id).unwrap_or_else(|| panic!("{id}: {:?}", types_of(&events))).dataschema.clone()
    };
    assert_eq!(schema_of(&one.id).as_deref(), Some("x.a@3"));
    assert!(schema_of(&two.id).unwrap_or_default().is_empty(), "several blocks: none named");
    assert!(schema_of(&none.id).unwrap_or_default().is_empty());
}
