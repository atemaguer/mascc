//! mascc.board.v1 messages as JSON, with the wire's camelCase JSON names (spec/board.md §10.1): what `--json`
//! prints. Empty fields are left out, as the canonical JSON mapping of proto3 does.

use mascc_proto::board::v1 as pb;
use serde_json::{json, Map, Value};

fn put(m: &mut Map<String, Value>, k: &str, v: Value) {
    let empty = match &v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
    };
    if !empty {
        m.insert(k.to_string(), v);
    }
}

pub fn value(v: &prost_types::Value) -> Value {
    use prost_types::value::Kind as K;
    match &v.kind {
        None | Some(K::NullValue(_)) => Value::Null,
        Some(K::BoolValue(b)) => (*b).into(),
        Some(K::NumberValue(n)) if n.fract() == 0.0 && n.abs() < 9.0e15 => json!(*n as i64),
        Some(K::NumberValue(n)) => json!(n),
        Some(K::StringValue(s)) => s.clone().into(),
        Some(K::ListValue(l)) => l.values.iter().map(value).collect(),
        Some(K::StructValue(s)) => structure(s),
    }
}

pub fn structure(s: &prost_types::Struct) -> Value {
    Value::Object(s.fields.iter().map(|(k, v)| (k.clone(), value(v))).collect())
}

pub fn to_value(v: &Value) -> prost_types::Value {
    use prost_types::value::Kind as K;
    let kind = match v {
        Value::Null => K::NullValue(0),
        Value::Bool(b) => K::BoolValue(*b),
        Value::Number(n) => K::NumberValue(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => K::StringValue(s.clone()),
        Value::Array(a) => K::ListValue(prost_types::ListValue { values: a.iter().map(to_value).collect() }),
        Value::Object(_) => K::StructValue(to_struct(v)),
    };
    prost_types::Value { kind: Some(kind) }
}

pub fn to_struct(v: &Value) -> prost_types::Struct {
    prost_types::Struct { fields: v.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), to_value(v))).collect()).unwrap_or_default() }
}

pub fn actor(a: &pb::Actor) -> Value {
    let mut m = Map::new();
    put(&mut m, "principal", a.principal.clone().into());
    put(&mut m, "profile", a.profile.clone().into());
    put(&mut m, "kind", a.kind.clone().into());
    Value::Object(m)
}

fn enum_name(full: &str, prefix: &str) -> String {
    full.strip_prefix(prefix).unwrap_or(full).to_string()
}

pub fn tier(t: i32) -> String {
    pb::Tier::try_from(t).map(|t| enum_name(t.as_str_name(), "TIER_").to_lowercase()).unwrap_or_else(|_| t.to_string())
}

pub fn state(s: i32) -> String {
    pb::TaskState::try_from(s).map(|s| enum_name(s.as_str_name(), "TASK_STATE_").to_lowercase()).unwrap_or_else(|_| s.to_string())
}

pub fn header(h: &Option<pb::ResponseHeader>) -> Value {
    let h = h.clone().unwrap_or_default();
    let mut m = Map::new();
    put(&mut m, "revision", h.revision.into());
    put(&mut m, "cursor", h.cursor.into());
    put(&mut m, "replayed", h.replayed.into());
    Value::Object(m)
}

pub fn item(i: &pb::Item) -> Value {
    let mut m = Map::new();
    put(&mut m, "id", i.id.clone().into());
    put(&mut m, "kind", i.kind.clone().into());
    if !i.message_kind_name.is_empty() {
        put(&mut m, "messageKind", i.message_kind_name.clone().into());
    }
    put(&mut m, "channel", i.channel.clone().into());
    put(&mut m, "seq", i.seq.into());
    put(&mut m, "shortKey", i.short_key.clone().into());
    put(&mut m, "thread", i.thread.clone().into());
    put(&mut m, "replyTo", i.reply_to.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "author", i.author.as_ref().map(actor).unwrap_or(Value::Null));
    put(&mut m, "tier", tier(i.tier).into());
    put(&mut m, "to", i.to.iter().map(actor).collect());
    put(&mut m, "title", i.title.clone().into());
    put(&mut m, "text", i.text.clone().into());
    put(&mut m, "labels", Value::Object(i.labels.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect()));
    put(&mut m, "data", data_blocks(&i.data));
    put(&mut m, "refs", refs(&i.refs));
    put(&mut m, "reactions", i.reactions.iter().map(|r| json!({"reaction": r.reaction, "actors": r.actors.iter().map(actor).collect::<Vec<_>>()})).collect());
    if let Some(t) = &i.task {
        let mut tm = Map::new();
        put(&mut tm, "state", state(t.state).into());
        put(&mut tm, "ready", t.ready.into());
        put(&mut tm, "owner", t.owner.as_ref().map(actor).unwrap_or(Value::Null));
        put(&mut tm, "holder", t.holder.as_ref().map(actor).unwrap_or(Value::Null));
        put(&mut tm, "pinned", t.pinned.as_ref().map(actor).unwrap_or(Value::Null));
        if let Some(acc) = &t.acceptance {
            let mut am = Map::new();
            put(&mut am, "text", acc.text.clone().into());
            put(&mut am, "command", acc.command.clone().map(Value::from).unwrap_or(Value::Null));
            put(&mut tm, "acceptance", Value::Object(am));
        }
        put(&mut tm, "scope", t.scope.clone().into());
        put(&mut tm, "result", t.result.as_ref().map(result).unwrap_or(Value::Null));
        put(&mut tm, "attempts", t.attempts.into());
        put(&mut tm, "maxAttempts", t.max_attempts.into());
        put(&mut tm, "progress", t.progress.clone().into());
        put(&mut tm, "verified", t.verified.clone().map(Value::from).unwrap_or(Value::Null));
        put(&mut tm, "stateReason", t.state_reason.clone().map(Value::from).unwrap_or(Value::Null));
        put(&mut tm, "claim", t.claim.as_ref().map(claim).unwrap_or(Value::Null));
        if t.state_before_block != 0 {
            put(&mut tm, "stateBeforeBlock", state(t.state_before_block).into());
        }
        m.insert("task".into(), Value::Object(tm));
    }
    put(&mut m, "revision", i.revision.into());
    put(&mut m, "createdAt", i.created_at.into());
    put(&mut m, "editedAt", i.edited_at.map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "deleted", i.deleted.into());
    put(&mut m, "hops", i.hops.into());
    put(&mut m, "proposalStatus", i.proposal_status.clone().map(Value::from).unwrap_or(Value::Null));
    Value::Object(m)
}

fn data_blocks(d: &[pb::DataBlock]) -> Value {
    d.iter().map(|b| json!({"schema": b.schema, "version": b.version, "data": b.data.as_ref().map(value).unwrap_or(Value::Null)})).collect()
}

fn refs(r: &[pb::Ref]) -> Value {
    r.iter().map(|r| json!({"kind": r.kind, "value": r.value, "repo": r.repo})).collect()
}

pub fn result(r: &pb::TaskResult) -> Value {
    let mut m = Map::new();
    put(&mut m, "text", r.text.clone().into());
    put(&mut m, "data", data_blocks(&r.data));
    put(&mut m, "refs", refs(&r.refs));
    Value::Object(m)
}

pub fn claim(c: &pb::Claim) -> Value {
    let mut m = Map::new();
    put(&mut m, "id", c.id.clone().into());
    put(&mut m, "task", c.task.clone().into());
    put(&mut m, "holder", c.holder.as_ref().map(actor).unwrap_or(Value::Null));
    put(&mut m, "token", c.token.into());
    put(&mut m, "attempt", c.attempt.into());
    put(&mut m, "takenAt", c.taken_at.into());
    put(&mut m, "expiresAt", c.expires_at.into());
    put(&mut m, "leaseMs", c.lease_ms.into());
    put(&mut m, "renewAfterMs", c.renew_after_ms.into());
    put(&mut m, "capped", c.capped.into());
    put(&mut m, "progress", c.progress.clone().into());
    Value::Object(m)
}

pub fn edge(e: &pb::Edge) -> Value {
    let mut m = Map::new();
    put(&mut m, "id", e.id.clone().into());
    put(&mut m, "fromItem", e.from_item.clone().into());
    put(&mut m, "toItem", e.to_item.clone().into());
    put(&mut m, "type", e.r#type.clone().into());
    put(&mut m, "blocking", e.blocking.into());
    put(&mut m, "data", e.data.as_ref().map(structure).unwrap_or(Value::Null));
    put(&mut m, "author", e.author.as_ref().map(actor).unwrap_or(Value::Null));
    put(&mut m, "revision", e.revision.into());
    Value::Object(m)
}

pub fn channel(c: &pb::Channel) -> Value {
    let mut m = Map::new();
    put(&mut m, "name", c.name.clone().into());
    put(&mut m, "lastSeq", c.last_seq.into());
    put(&mut m, "unread", c.unread.into());
    put(&mut m, "mentions", c.mentions.into());
    put(&mut m, "direct", c.direct.into());
    Value::Object(m)
}

pub fn thread(t: &pb::ThreadSummary) -> Value {
    json!({
        "root": t.root.as_ref().map(item).unwrap_or(Value::Null),
        "replies": t.replies,
        "last": t.last.as_ref().map(item).unwrap_or(Value::Null),
    })
}

pub fn schema(s: &pb::Schema) -> Value {
    let mut m = Map::new();
    put(&mut m, "name", s.name.clone().into());
    put(&mut m, "version", s.version.into());
    put(&mut m, "document", s.document.as_ref().map(structure).unwrap_or(Value::Null));
    put(&mut m, "revision", s.revision.into());
    Value::Object(m)
}

pub fn grant(g: &pb::Grant) -> Value {
    let mut m = Map::new();
    put(&mut m, "id", g.id.clone().into());
    put(&mut m, "principal", g.principal.clone().into());
    put(&mut m, "profile", g.profile.clone().into());
    put(&mut m, "pattern", g.pattern.clone().into());
    m.insert("verbs".into(), g.verbs.clone().into());
    put(&mut m, "revision", g.revision.into());
    Value::Object(m)
}

pub fn event(e: &pb::Event) -> Value {
    use pb::event::Body;
    let mut m = Map::new();
    put(&mut m, "id", e.id.clone().into());
    put(&mut m, "source", e.source.clone().into());
    put(&mut m, "type", e.r#type.clone().into());
    put(&mut m, "subject", e.subject.clone().into());
    put(&mut m, "time", e.time.into());
    put(&mut m, "dataschema", e.dataschema.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "revision", e.revision.into());
    put(&mut m, "cursor", e.cursor.clone().into());
    put(&mut m, "channel", e.channel.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "thread", e.thread.clone().map(Value::from).unwrap_or(Value::Null));
    match &e.body {
        Some(Body::ChannelCreated(c)) => put(&mut m, "channelCreated", channel(c)),
        Some(Body::Item(i)) => put(&mut m, "item", item(i)),
        Some(Body::TaskState(t)) => put(
            &mut m,
            "taskState",
            json!({"task": t.task.as_ref().map(item).unwrap_or(Value::Null), "oldState": state(t.old_state), "reason": t.reason}),
        ),
        Some(Body::Schema(s)) => put(&mut m, "schema", json!({"name": s.name, "version": s.version})),
        Some(Body::Grant(g)) => put(&mut m, "grant", grant(g)),
        Some(Body::Claim(c)) => put(&mut m, "claim", claim(c)),
        Some(Body::Edge(x)) => put(&mut m, "edge", edge(x)),
        Some(Body::Wake(w)) => put(&mut m, "wake", wake(w)),
        Some(Body::Presence(p)) => put(&mut m, "presence", json!({"actor": p.actor.as_ref().map(actor), "presence": p.presence})),
        None => {}
    }
    Value::Object(m)
}

pub fn wake(w: &pb::Wake) -> Value {
    let mut m = Map::new();
    put(&mut m, "id", w.id.clone().into());
    put(&mut m, "actor", w.actor.as_ref().map(actor).unwrap_or(Value::Null));
    put(&mut m, "thread", w.thread.clone().into());
    put(&mut m, "channel", w.channel.clone().into());
    put(&mut m, "reason", w.reason.clone().into());
    put(&mut m, "firstItem", w.first_item.clone().into());
    put(&mut m, "priority", w.priority.into());
    put(&mut m, "notBefore", w.not_before.into());
    put(&mut m, "count", w.count.into());
    put(&mut m, "createdAt", w.created_at.into());
    put(&mut m, "deferredBy", w.deferred_by.clone().map(Value::from).unwrap_or(Value::Null));
    Value::Object(m)
}

pub fn error(e: &pb::BoardError) -> Value {
    let mut m = Map::new();
    put(&mut m, "code", e.code.clone().into());
    put(&mut m, "reason", e.reason.clone().into());
    put(&mut m, "message", e.message.clone().into());
    put(&mut m, "next", e.next.clone().into());
    put(&mut m, "revision", e.revision.into());
    put(&mut m, "currentRevision", e.current_revision.map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "newer", e.newer.clone().into());
    put(&mut m, "labels", Value::Object(e.labels.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect()));
    put(&mut m, "holder", e.holder.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "state", e.state.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "oldestCursor", e.oldest_cursor.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "verb", e.verb.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "channel", e.channel.clone().map(Value::from).unwrap_or(Value::Null));
    put(&mut m, "decidedBy", e.decided_by.clone().map(Value::from).unwrap_or(Value::Null));
    Value::Object(m)
}
